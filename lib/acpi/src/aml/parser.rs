//! AML bytecode namespace loader (ACPI 6.5 §20).
//!
//! Walks DSDT/SSDT definition blocks safely with bounded recursion and strict
//! slice bounds, populating the namespace with devices, scopes, methods,
//! named constants/packages/buffers, operation regions, fields, power
//! resources, and thermal zones.

use alloc::string::String;
use alloc::vec::Vec;

use super::{AmlContext, AmlError, AmlObject, FieldEntry, OpRegionSpace, Value};

const MAX_DEPTH: usize = 64;

pub(crate) struct Reader<'a> {
    pub(crate) data: &'a [u8],
    pub(crate) pos: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    pub(crate) fn peek(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    pub(crate) fn u8(&mut self) -> Result<u8, AmlError> {
        let b = *self.data.get(self.pos).ok_or(AmlError::UnexpectedEof)?;
        self.pos += 1;
        Ok(b)
    }

    pub(crate) fn u16(&mut self) -> Result<u16, AmlError> {
        let s = self.slice(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }

    pub(crate) fn u32(&mut self) -> Result<u32, AmlError> {
        let s = self.slice(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    pub(crate) fn u64(&mut self) -> Result<u64, AmlError> {
        let s = self.slice(8)?;
        Ok(u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
    }

    pub(crate) fn slice(&mut self, n: usize) -> Result<&'a [u8], AmlError> {
        let end = self.pos.checked_add(n).ok_or(AmlError::UnexpectedEof)?;
        let s = self.data.get(self.pos..end).ok_or(AmlError::UnexpectedEof)?;
        self.pos = end;
        Ok(s)
    }

    /// Reads an AML `PkgLength` (ACPI 6.5 §20.2.4) and returns the sub-slice
    /// covering the package body (excluding the `PkgLength` bytes themselves).
    pub(crate) fn pkg_body(&mut self) -> Result<&'a [u8], AmlError> {
        let start = self.pos;
        let lead = self.u8()?;
        let follow = usize::from(lead >> 6);
        let total_len = if follow == 0 {
            usize::from(lead & 0x3f)
        } else {
            let mut len = usize::from(lead & 0x0f);
            for i in 0..follow {
                let b = usize::from(self.u8()?);
                len |= b << (4 + i * 8);
            }
            len
        };
        let hdr_len = 1 + follow;
        if total_len < hdr_len {
            return Err(AmlError::BadPkgLength);
        }
        let end = start.checked_add(total_len).ok_or(AmlError::BadPkgLength)?;
        if end > self.data.len() {
            return Err(AmlError::UnexpectedEof);
        }
        let body = &self.data[self.pos..end];
        self.pos = end;
        Ok(body)
    }

    /// Reads an AML `NameString` (`\`, `^`..., segments) without advancing
    /// past invalid bytes.
    pub(crate) fn name_string(&mut self) -> Result<RawName, AmlError> {
        let mut root = false;
        let mut parents = 0usize;
        if self.peek() == Some(b'\\') {
            self.pos += 1;
            root = true;
        } else {
            while self.peek() == Some(b'^') {
                self.pos += 1;
                parents += 1;
            }
        }
        let mut segs = Vec::new();
        match self.peek() {
            Some(0x00) => {
                self.pos += 1;
            }
            Some(0x2e) => {
                // DualNamePrefix
                self.pos += 1;
                segs.push(self.name_seg()?);
                segs.push(self.name_seg()?);
            }
            Some(0x2f) => {
                // MultiNamePrefix
                self.pos += 1;
                let count = usize::from(self.u8()?);
                segs.reserve(count);
                for _ in 0..count {
                    segs.push(self.name_seg()?);
                }
            }
            Some(b) if is_lead_name_char(b) => {
                segs.push(self.name_seg()?);
            }
            _ => return Err(AmlError::BadName),
        }
        Ok(RawName { root, parents, segs })
    }

    fn name_seg(&mut self) -> Result<[u8; 4], AmlError> {
        let s = self.slice(4)?;
        if !is_lead_name_char(s[0]) || !s[1..].iter().all(|&b| is_name_char(b)) {
            return Err(AmlError::BadName);
        }
        Ok([s[0], s[1], s[2], s[3]])
    }

    pub(crate) fn cstring(&mut self) -> Result<String, AmlError> {
        let start = self.pos;
        while self.pos < self.data.len() {
            if self.data[self.pos] == 0 {
                let s = String::from_utf8_lossy(&self.data[start..self.pos]).into_owned();
                self.pos += 1;
                return Ok(s);
            }
            self.pos += 1;
        }
        Err(AmlError::UnexpectedEof)
    }
}

pub(crate) fn is_lead_name_char(b: u8) -> bool {
    b.is_ascii_uppercase() || b == b'_'
}

pub(crate) fn is_name_char(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'
}

pub(crate) fn is_name_start(b: u8) -> bool {
    b == b'\\' || b == b'^' || b == 0x2e || b == 0x2f || is_lead_name_char(b)
}

#[derive(Debug, Clone)]
pub(crate) struct RawName {
    pub(crate) root: bool,
    pub(crate) parents: usize,
    pub(crate) segs: Vec<[u8; 4]>,
}

impl RawName {
    pub(crate) fn resolve_in(&self, scope: &str) -> String {
        let mut parts: Vec<String> = if self.root {
            Vec::new()
        } else {
            scope
                .trim_start_matches('\\')
                .split('.')
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        };
        for _ in 0..self.parents {
            parts.pop();
        }
        for seg in &self.segs {
            let s = core::str::from_utf8(seg).unwrap_or("____");
            parts.push(String::from(s));
        }
        if parts.is_empty() {
            String::from("\\")
        } else {
            let mut out = String::from("\\");
            for (i, p) in parts.iter().enumerate() {
                if i > 0 {
                    out.push('.');
                }
                out.push_str(p);
            }
            out
        }
    }
}

/// Parses a static `DataObject` (used for `NameOp`, `PackageOp`, `BufferOp`,
/// etc.). Returns `None` if the next opcode is not a static data literal.
pub(crate) fn parse_data_object(r: &mut Reader<'_>, depth: usize) -> Result<Value, AmlError> {
    if depth >= MAX_DEPTH {
        return Err(AmlError::DepthExceeded);
    }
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
        0x11 => {
            // BufferOp: PkgLength TermArg ByteList
            let body = r.pkg_body()?;
            let mut br = Reader::new(body);
            let declared_len = parse_int_or_skip(&mut br, depth + 1).unwrap_or(0);
            let raw = &br.data[br.pos..];
            let target = usize::try_from(declared_len).unwrap_or(raw.len()).min(1 << 20);
            let mut buf = raw.to_vec();
            if buf.len() < target {
                buf.resize(target, 0);
            }
            Ok(Value::Buffer(buf))
        }
        0x12 => {
            // PackageOp: PkgLength NumElements PackageElementList
            let body = r.pkg_body()?;
            let mut pr = Reader::new(body);
            let _num = pr.u8()?;
            let mut elems = Vec::new();
            while pr.remaining() > 0 {
                if let Some(b) = pr.peek()
                    && is_name_start(b)
                {
                    let name = pr.name_string()?;
                    elems.push(Value::NameRef(name.resolve_in("\\")));
                } else {
                    match parse_data_object(&mut pr, depth + 1) {
                        Ok(v) => elems.push(v),
                        Err(_) => break,
                    }
                }
            }
            Ok(Value::Package(elems))
        }
        0x13 => {
            // VarPackageOp: PkgLength VarNumElements PackageElementList
            let body = r.pkg_body()?;
            let mut pr = Reader::new(body);
            let _ = parse_int_or_skip(&mut pr, depth + 1);
            let mut elems = Vec::new();
            while pr.remaining() > 0 {
                if let Some(b) = pr.peek()
                    && is_name_start(b)
                {
                    let name = pr.name_string()?;
                    elems.push(Value::NameRef(name.resolve_in("\\")));
                } else {
                    match parse_data_object(&mut pr, depth + 1) {
                        Ok(v) => elems.push(v),
                        Err(_) => break,
                    }
                }
            }
            Ok(Value::Package(elems))
        }
        0x5b => {
            let ext = r.u8()?;
            if ext == 0x30 {
                Ok(Value::Integer(2)) // RevisionOp
            } else {
                Err(AmlError::UnsupportedOpcode(0x5b00 | u16::from(ext)))
            }
        }
        other => Err(AmlError::UnsupportedOpcode(u16::from(other))),
    }
}

/// An operation region's offset or length: a literal, or the bytecode of an
/// expression to evaluate on each access.
enum RegionArg {
    Lit(u64),
    Expr(Vec<u8>),
}

impl RegionArg {
    fn split(self) -> (u64, Option<Vec<u8>>) {
        match self {
            RegionArg::Lit(v) => (v, None),
            RegionArg::Expr(b) => (0, Some(b)),
        }
    }
}

fn region_arg(r: &mut Reader<'_>, depth: usize) -> Result<RegionArg, AmlError> {
    if matches!(r.peek(), Some(0x00 | 0x01 | 0xff | 0x0a | 0x0b | 0x0c | 0x0e)) {
        return parse_int_or_skip(r, depth)
            .map(RegionArg::Lit)
            .ok_or(AmlError::UnexpectedEof);
    }
    let start = r.pos;
    skip_term_arg(r, depth)?;
    Ok(RegionArg::Expr(r.data[start..r.pos].to_vec()))
}

fn parse_int_or_skip(r: &mut Reader<'_>, depth: usize) -> Option<u64> {
    match r.peek()? {
        0x00 => {
            r.pos += 1;
            Some(0)
        }
        0x01 => {
            r.pos += 1;
            Some(1)
        }
        0xff => {
            r.pos += 1;
            Some(u64::MAX)
        }
        0x0a => {
            r.pos += 1;
            r.u8().ok().map(u64::from)
        }
        0x0b => {
            r.pos += 1;
            r.u16().ok().map(u64::from)
        }
        0x0c => {
            r.pos += 1;
            r.u32().ok().map(u64::from)
        }
        0x0e => {
            r.pos += 1;
            r.u64().ok()
        }
        _ => {
            if depth < MAX_DEPTH {
                let _ = skip_term_arg(r, depth + 1);
            }
            None
        }
    }
}

/// The fields a `FieldList` declares, as `(path, entry)`.
pub(crate) fn parse_field_list(
    scope: &str,
    region_path: &str,
    mut r: Reader<'_>,
    flags: u8,
) -> Vec<(String, FieldEntry)> {
    let mut out = Vec::new();
    let mut bit_offset = 0u32;
    let mut access_width = access_bits(flags);
    let update = (flags >> 5) & 0x03;
    while r.remaining() > 0 {
        let Ok(b) = r.u8() else { break };
        match b {
            0x00 => {
                // ReservedField: PkgLength (bits to skip)
                if let Ok(skip_bits) = read_pkg_int(&mut r) {
                    bit_offset = bit_offset.saturating_add(skip_bits);
                } else {
                    break;
                }
            }
            0x01 => {
                // AccessField: AccessType AccessAttrib. The type sets the unit
                // for the fields that follow.
                match r.slice(2) {
                    Ok(a) => access_width = access_bits(a[0]),
                    Err(_) => break,
                }
            }
            0x02 => {
                // ConnectField: NameString | BufferData
                if r.peek() == Some(0x11) {
                    r.pos += 1;
                    let _ = r.pkg_body();
                } else {
                    let _ = r.name_string();
                }
            }
            0x03 => {
                // ExtendedAccessField: AccessType ExtendedAccessAttrib AccessLength
                if r.slice(3).is_err() {
                    break;
                }
            }
            lead if is_lead_name_char(lead) => {
                r.pos -= 1;
                let Ok(seg) = r.slice(4) else { break };
                let Ok(bit_len) = read_pkg_int(&mut r) else { break };
                let seg_str = core::str::from_utf8(seg).unwrap_or("____");
                let full = join_path(scope, seg_str);
                out.push((
                    full,
                    FieldEntry {
                        region: String::from(region_path),
                        bit_offset,
                        bit_len,
                        access_width,
                        update,
                    },
                ));
                bit_offset = bit_offset.saturating_add(bit_len);
            }
            _ => break,
        }
    }
    out
}

/// The access unit, in bits, of a `FieldFlags`/`AccessType` byte. `AnyAcc`,
/// `ByteAcc` and `BufferAcc` use bytes.
fn access_bits(flags: u8) -> u8 {
    match flags & 0x0f {
        2 => 16,
        3 => 32,
        4 => 64,
        _ => 8,
    }
}

fn read_pkg_int(r: &mut Reader<'_>) -> Result<u32, AmlError> {
    let lead = r.u8()?;
    let follow = usize::from(lead >> 6);
    if follow == 0 {
        Ok(u32::from(lead & 0x3f))
    } else {
        let mut len = u32::from(lead & 0x0f);
        for i in 0..follow {
            len |= u32::from(r.u8()?) << (4 + i * 8);
        }
        Ok(len)
    }
}

pub(crate) fn join_path(scope: &str, seg: &str) -> String {
    if scope == "\\" || scope.is_empty() {
        let mut s = String::from("\\");
        s.push_str(seg);
        s
    } else {
        let mut s = String::from(scope);
        s.push('.');
        s.push_str(seg);
        s
    }
}

/// Loads a list of AML term objects inside `scope`.
#[allow(clippy::too_many_lines)]
pub(crate) fn load_term_list(ctx: &mut AmlContext, scope: &str, bytes: &[u8], depth: usize) -> Result<(), AmlError> {
    if depth >= MAX_DEPTH {
        return Err(AmlError::DepthExceeded);
    }
    let mut r = Reader::new(bytes);

    while r.remaining() > 0 {
        let op = r.u8()?;
        match op {
            0x06 => {
                // AliasOp: NameString NameString
                let src = r.name_string()?;
                let alias = r.name_string()?;
                let src_path = src.resolve_in(scope);
                let alias_path = alias.resolve_in(scope);
                ctx.insert(alias_path, AmlObject::Alias(src_path));
            }
            0x08 => {
                // NameOp: NameString DataRefObject
                let name = r.name_string()?;
                let path = name.resolve_in(scope);
                if let Ok(val) = parse_data_object(&mut r, depth + 1) {
                    let fixed = resolve_package_names(val, scope);
                    ctx.insert(path, AmlObject::Value(fixed));
                } else {
                    // Fallback: skip complex initializer safely.
                    let _ = skip_term_arg(&mut r, depth + 1);
                }
            }
            0x10 => {
                // ScopeOp: PkgLength NameString TermList
                let body = r.pkg_body()?;
                let mut sr = Reader::new(body);
                if let Ok(name) = sr.name_string() {
                    let next_scope = name.resolve_in(scope);
                    if let Err(e) = load_term_list(ctx, &next_scope, &sr.data[sr.pos..], depth + 1) {
                        ctx.note_error(&next_scope, e);
                    }
                }
            }
            0x14 => {
                // MethodOp: PkgLength NameString MethodFlags TermList
                let body = r.pkg_body()?;
                let mut mr = Reader::new(body);
                if let Ok(name) = mr.name_string()
                    && let Ok(flags) = mr.u8()
                {
                    let path = name.resolve_in(scope);
                    ctx.insert(
                        path,
                        AmlObject::Method {
                            arg_count: flags & 0x07,
                            serialized: flags & 0x08 != 0,
                            scope: String::from(scope),
                            body: mr.data[mr.pos..].to_vec(),
                        },
                    );
                }
            }
            0x15 => {
                // ExternalOp: NameString ObjectType ArgumentCount
                let _ = r.name_string();
                let _ = r.slice(2);
            }
            0x5b => {
                let ext = r.u8()?;
                match ext {
                    0x01 => {
                        // MutexOp: NameString SyncFlags
                        if let Ok(name) = r.name_string() {
                            let _ = r.u8();
                            ctx.insert(name.resolve_in(scope), AmlObject::Mutex);
                        }
                    }
                    0x02 => {
                        // EventOp: NameString
                        let _ = r.name_string();
                    }
                    0x80 => {
                        // OpRegionOp: NameString RegionSpace RegionOffset RegionLen
                        if let Ok(name) = r.name_string()
                            && let Ok(space_byte) = r.u8()
                        {
                            let path = name.resolve_in(scope);
                            let offset = region_arg(&mut r, depth + 1);
                            let length = region_arg(&mut r, depth + 1);
                            match (offset, length) {
                                (Ok(o), Ok(l)) => {
                                    let (offset, offset_expr) = o.split();
                                    let (length, length_expr) = l.split();
                                    ctx.insert(
                                        path,
                                        AmlObject::OpRegion {
                                            space: OpRegionSpace::from_byte(space_byte),
                                            offset,
                                            length,
                                            offset_expr,
                                            length_expr,
                                        },
                                    );
                                }
                                // Not stored: a region whose extent we cannot
                                // read must fail on use, not read address 0.
                                (Err(e), _) | (_, Err(e)) => {
                                    ctx.note_error(&path, e);
                                    break;
                                }
                            }
                        }
                    }
                    0x81 => {
                        // FieldOp: PkgLength NameString FieldFlags FieldList
                        let body = r.pkg_body()?;
                        let mut fr = Reader::new(body);
                        if let Ok(region) = fr.name_string()
                            && let Ok(flags) = fr.u8()
                        {
                            let rpath = region.resolve_in(scope);
                            for (path, f) in parse_field_list(scope, &rpath, Reader::new(&fr.data[fr.pos..]), flags) {
                                ctx.insert(path, AmlObject::Field(f));
                            }
                        }
                    }
                    0x82 => {
                        // DeviceOp: PkgLength NameString TermList
                        let body = r.pkg_body()?;
                        let mut dr = Reader::new(body);
                        if let Ok(name) = dr.name_string() {
                            let dev_path = name.resolve_in(scope);
                            ctx.insert(dev_path.clone(), AmlObject::Device);
                            if let Err(e) = load_term_list(ctx, &dev_path, &dr.data[dr.pos..], depth + 1) {
                                ctx.note_error(&dev_path, e);
                            }
                        }
                    }
                    0x83 => {
                        // ProcessorOp: PkgLength NameString ProcID PblkAddr PblkLen TermList
                        let body = r.pkg_body()?;
                        let mut pr = Reader::new(body);
                        if let Ok(name) = pr.name_string()
                            && let Ok(id) = pr.u8()
                            && let Ok(pblk_addr) = pr.u32()
                            && let Ok(pblk_len) = pr.u8()
                        {
                            let path = name.resolve_in(scope);
                            ctx.insert(
                                path.clone(),
                                AmlObject::Processor {
                                    id,
                                    pblk_addr,
                                    pblk_len,
                                },
                            );
                            if let Err(e) = load_term_list(ctx, &path, &pr.data[pr.pos..], depth + 1) {
                                ctx.note_error(&path, e);
                            }
                        }
                    }
                    0x84 => {
                        // PowerResOp: PkgLength NameString SystemLevel ResourceOrder TermList
                        let body = r.pkg_body()?;
                        let mut pr = Reader::new(body);
                        if let Ok(name) = pr.name_string()
                            && let Ok(system_level) = pr.u8()
                            && let Ok(resource_order) = pr.u16()
                        {
                            let path = name.resolve_in(scope);
                            ctx.insert(
                                path.clone(),
                                AmlObject::PowerResource {
                                    system_level,
                                    resource_order,
                                },
                            );
                            if let Err(e) = load_term_list(ctx, &path, &pr.data[pr.pos..], depth + 1) {
                                ctx.note_error(&path, e);
                            }
                        }
                    }
                    0x85 => {
                        // ThermalZoneOp: PkgLength NameString TermList
                        let body = r.pkg_body()?;
                        let mut tr = Reader::new(body);
                        if let Ok(name) = tr.name_string() {
                            let path = name.resolve_in(scope);
                            ctx.insert(path.clone(), AmlObject::ThermalZone);
                            if let Err(e) = load_term_list(ctx, &path, &tr.data[tr.pos..], depth + 1) {
                                ctx.note_error(&path, e);
                            }
                        }
                    }
                    0x86 | 0x87 => {
                        // IndexFieldOp / BankFieldOp (PkgLength)
                        let _ = r.pkg_body();
                    }
                    0x88 => {
                        // DataTableRegionOp: NameString 3*TermArg
                        let _ = r.name_string();
                        for _ in 0..3 {
                            let _ = skip_term_arg(&mut r, depth + 1);
                        }
                    }
                    _ => {
                        // Unknown extended opcode at top level: skip cleanly.
                        r.pos -= 2;
                        if let Err(e) = skip_term_arg(&mut r, depth + 1) {
                            ctx.note_error(scope, e);
                            break;
                        }
                    }
                }
            }
            0xa0..=0xa2 => {
                // Top-level If / Else / While: skip their PkgLength block.
                // (For IfOp, static declarations inside may appear in some
                // SSDTs, but skipping cleanly avoids executing side-effects
                // at table load time.)
                let _ = r.pkg_body();
            }
            0xa3 => {} // NoopOp
            _ => {
                r.pos -= 1;
                if let Err(e) = skip_term_arg(&mut r, depth + 1) {
                    ctx.note_error(scope, e);
                    break;
                }
            }
        }
    }
    Ok(())
}

fn resolve_package_names(v: Value, scope: &str) -> Value {
    match v {
        Value::NameRef(raw) => {
            if raw.starts_with('\\') {
                Value::NameRef(raw)
            } else {
                Value::NameRef(join_path(scope, &raw))
            }
        }
        Value::Package(items) => Value::Package(
            items
                .into_iter()
                .map(|item| resolve_package_names(item, scope))
                .collect(),
        ),
        other => other,
    }
}

/// Skips a single AML term/statement safely without panicking.
#[allow(clippy::too_many_lines)]
pub(crate) fn skip_term_arg(r: &mut Reader<'_>, depth: usize) -> Result<(), AmlError> {
    if depth >= MAX_DEPTH {
        return Err(AmlError::DepthExceeded);
    }
    let op = r.u8()?;
    match op {
        0x00 | 0x01 | 0xff | 0x60..=0x6e | 0xa3 | 0x9f | 0xa5 | 0xcc => Ok(()),
        0x0a => r.u8().map(|_| ()),
        0x0b => r.u16().map(|_| ()),
        0x0c => r.u32().map(|_| ()),
        0x0e => r.u64().map(|_| ()),
        0x0d => r.cstring().map(|_| ()),
        0x10..=0x14 | 0xa0..=0xa2 => r.pkg_body().map(|_| ()),
        // Unary ops (1 arg)
        0x71 | 0x75 | 0x76 | 0x83 | 0x87 | 0x8e | 0x92 | 0x96 | 0x99 | 0xa4 => skip_term_arg(r, depth + 1),
        // Binary ops (2 args)
        0x70 | 0x80 | 0x81 | 0x82 | 0x86 | 0x8a..=0x8d | 0x8f | 0x90 | 0x91 | 0x93..=0x95 | 0x97 | 0x98 | 0x9c => {
            skip_term_arg(r, depth + 1)?;
            skip_term_arg(r, depth + 1)
        }
        // Ternary ops (3 args)
        0x72..=0x74 | 0x77 | 0x79..=0x7f | 0x84 | 0x85 | 0x88 | 0x9e => {
            skip_term_arg(r, depth + 1)?;
            skip_term_arg(r, depth + 1)?;
            skip_term_arg(r, depth + 1)
        }
        // Quaternary ops (4 args: Divide, Mid, CreateField)
        0x78 => {
            for _ in 0..4 {
                skip_term_arg(r, depth + 1)?;
            }
            Ok(())
        }
        0x5b => {
            let ext = r.u8()?;
            match ext {
                0x12 => {
                    // CondRefOfOp: 2 args
                    skip_term_arg(r, depth + 1)?;
                    skip_term_arg(r, depth + 1)
                }
                0x13 => {
                    // CreateFieldOp: 4 args
                    for _ in 0..4 {
                        skip_term_arg(r, depth + 1)?;
                    }
                    Ok(())
                }
                0x20..=0x22 | 0x26..=0x28 => skip_term_arg(r, depth + 1),
                0x23 => {
                    // AcquireOp: SuperName Timeout(u16)
                    skip_term_arg(r, depth + 1)?;
                    r.u16().map(|_| ())
                }
                0x24 | 0x25 | 0x29 => {
                    skip_term_arg(r, depth + 1)?;
                    skip_term_arg(r, depth + 1)
                }
                0x81..=0x87 => r.pkg_body().map(|_| ()),
                _ => Ok(()),
            }
        }
        b if is_name_start(b) => {
            r.pos -= 1;
            let _ = r.name_string()?;
            Ok(())
        }
        _ => Ok(()),
    }
}

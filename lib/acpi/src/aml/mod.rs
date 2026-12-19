//! Pure-Rust `no_std` + `alloc` AML namespace loader and interpreter
//! (ACPI 6.5).
//!
//! Covers device discovery (`_HID`, `_CID`, `_UID`, `_ADR`, `_STA`, `_CRS`,
//! `_PRT`, `_DEP`, `_PR0`), power-off (`\_S5`), and operation regions
//! (including PCC subspaces for `SoC` clock/power methods on the Orange Pi 6
//! Plus). Unresolved firmware references are recorded rather than panicking.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

pub mod crs;
mod eval;
mod parser;
#[cfg(test)]
mod tests_exec;

pub use crs::{CrsResource, parse_crs};

/// AML loading or evaluation error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AmlError {
    BadTable,
    UnexpectedEof,
    BadPkgLength,
    BadName,
    DepthExceeded,
    StepLimit,
    NotFound,
    UnsupportedOpcode(u16),
    /// An operation region the host cannot reach (PCC, EC, GPIO, ...), or
    /// that the region's declaration made unusable.
    RegionUnsupported,
    /// An access beyond the end of its operation region or buffer.
    OutOfRegion,
    /// A region's offset or length could not be worked out.
    BadRegion,
    /// `Stall`/`Sleep` asked for more time than one evaluation may spend.
    Timeout,
    /// A method returned a value of the wrong kind (`_OSC` without a buffer).
    BadReturn,
}

impl fmt::Display for AmlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            AmlError::BadTable => f.write_str("invalid AML table header"),
            AmlError::UnexpectedEof => f.write_str("unexpected end of AML bytecode"),
            AmlError::BadPkgLength => f.write_str("invalid AML PkgLength"),
            AmlError::BadName => f.write_str("invalid AML NameString"),
            AmlError::DepthExceeded => f.write_str("AML recursion depth exceeded"),
            AmlError::StepLimit => f.write_str("AML evaluation step limit exceeded"),
            AmlError::NotFound => f.write_str("AML object not found"),
            AmlError::UnsupportedOpcode(op) => write!(f, "unsupported AML opcode {op:#x}"),
            AmlError::RegionUnsupported => f.write_str("AML operation region not reachable"),
            AmlError::OutOfRegion => f.write_str("AML access beyond its region or buffer"),
            AmlError::BadRegion => f.write_str("AML operation region has no usable offset or length"),
            AmlError::Timeout => f.write_str("AML evaluation spent its time budget in Stall/Sleep"),
            AmlError::BadReturn => f.write_str("AML method returned the wrong kind of value"),
        }
    }
}

/// ACPI Operation Region address space (ACPI 6.5 §5.5.2.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpRegionSpace {
    SystemMemory,
    SystemIo,
    PciConfig,
    EmbeddedControl,
    Smbus,
    SystemCmos,
    PciBarTarget,
    Ipmi,
    GeneralPurposeIo,
    GenericSerialBus,
    Pcc,
    Oem(u8),
}

impl OpRegionSpace {
    #[must_use]
    pub const fn from_byte(b: u8) -> Self {
        match b {
            0x00 => Self::SystemMemory,
            0x01 => Self::SystemIo,
            0x02 => Self::PciConfig,
            0x03 => Self::EmbeddedControl,
            0x04 => Self::Smbus,
            0x05 => Self::SystemCmos,
            0x06 => Self::PciBarTarget,
            0x07 => Self::Ipmi,
            0x08 => Self::GeneralPurposeIo,
            0x09 => Self::GenericSerialBus,
            0x0a => Self::Pcc,
            other => Self::Oem(other),
        }
    }
}

/// Runtime AML value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Uninitialized,
    Integer(u64),
    String(String),
    Buffer(Vec<u8>),
    Package(Vec<Value>),
    NameRef(String),
}

impl Value {
    /// Coerces an AML value to an integer (returns 0 for non-integer types).
    #[must_use]
    pub fn as_int(&self) -> u64 {
        match self {
            Value::Integer(n) => *n,
            Value::Buffer(b) => {
                let mut acc = 0u64;
                for (i, &byte) in b.iter().take(8).enumerate() {
                    acc |= u64::from(byte) << (i * 8);
                }
                acc
            }
            _ => 0,
        }
    }

    /// Formats a `_HID` / `_CID` value (either a string or EISA compressed u32).
    #[must_use]
    pub fn as_hid(&self) -> Option<String> {
        match self {
            Value::String(s) => Some(s.clone()),
            Value::Integer(n) => u32::try_from(*n).ok().map(decode_eisa_id),
            _ => None,
        }
    }
}

/// Decodes a 32-bit ACPI compressed EISA ID (e.g. `0x080ad041` -> `"PNP0A08"`).
#[must_use]
pub fn decode_eisa_id(raw: u32) -> String {
    let swapped = raw.swap_bytes();
    let c1 = (((swapped >> 26) & 0x1f) as u8).wrapping_add(b'@') as char;
    let c2 = (((swapped >> 21) & 0x1f) as u8).wrapping_add(b'@') as char;
    let c3 = (((swapped >> 16) & 0x1f) as u8).wrapping_add(b'@') as char;
    let prod = (swapped & 0xffff) as u16;
    format!("{c1}{c2}{c3}{prod:04X}")
}

/// Field inside an Operation Region.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldEntry {
    pub region: String,
    pub bit_offset: u32,
    pub bit_len: u32,
    /// Access unit in bits: 8, 16, 32 or 64.
    pub access_width: u8,
    /// `UpdateRule`: 0 preserve, 1 write as ones, 2 write as zeros.
    pub update: u8,
}

/// Where a buffer field's bytes live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BufSrc {
    Named(String),
    Local(usize),
    Arg(usize),
}

/// Functions the interpreter provides itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Builtin {
    /// `\_OSI(string)`.
    Osi,
}

/// Entry stored in the AML namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AmlObject {
    Value(Value),
    Method {
        arg_count: u8,
        serialized: bool,
        scope: String,
        body: Vec<u8>,
    },
    Device,
    Processor {
        id: u8,
        pblk_addr: u32,
        pblk_len: u8,
    },
    PowerResource {
        system_level: u8,
        resource_order: u16,
    },
    ThermalZone,
    Mutex,
    /// `offset_expr` / `length_expr` hold the bytecode of a declaration whose
    /// offset or length is not a literal; they are evaluated on each access,
    /// since what they name may be defined later in the table.
    OpRegion {
        space: OpRegionSpace,
        offset: u64,
        length: u64,
        offset_expr: Option<Vec<u8>>,
        length_expr: Option<Vec<u8>>,
    },
    Field(FieldEntry),
    /// `CreateBitField`/`CreateByteField`/.../`CreateField`: a window onto
    /// the bytes of a buffer.
    BufferField {
        src: BufSrc,
        bit_offset: u64,
        bit_len: u64,
    },
    Builtin(Builtin),
    Alias(String),
}

/// A PCI function in a given segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PciLoc {
    pub seg: u16,
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
}

/// Platform callbacks: Operation Region access (MMIO, I/O, PCI config) and
/// time. A space the platform cannot reach is `Err(RegionUnsupported)`,
/// never a made-up value.
pub trait AmlHost {
    /// Reads `width_bits` (8/16/32/64) at absolute `addr` in `space`
    /// (`SystemMemory`, `SystemIo`, `Pcc`, ...; not `PciConfig`).
    fn read_region(&mut self, space: OpRegionSpace, addr: u64, width_bits: u8) -> Result<u64, AmlError>;
    fn write_region(&mut self, space: OpRegionSpace, addr: u64, width_bits: u8, value: u64) -> Result<(), AmlError>;
    /// Reads `width_bits` at byte `offset` of `loc`'s configuration space.
    fn read_pci(&mut self, loc: PciLoc, offset: u16, width_bits: u8) -> Result<u64, AmlError>;
    fn write_pci(&mut self, loc: PciLoc, offset: u16, width_bits: u8, value: u64) -> Result<(), AmlError>;
    /// Whether `space` is one the host serves, so `_REG(space, 1)` is true.
    fn handles(&self, space: OpRegionSpace) -> bool;
    /// `Stall`: busy-waits `us` microseconds.
    fn stall_us(&mut self, us: u64);
    /// `Sleep`: waits `ms` milliseconds.
    fn sleep_ms(&mut self, ms: u64);
    /// `Timer`: a monotonic count of 100 ns units.
    fn timer_100ns(&mut self) -> u64;
}

/// A host with no hardware, for tests and static table queries. Memory and
/// I/O read as zero and writes vanish. Time is virtual: `Stall` and `Sleep`
/// advance it, so timeout loops finish.
#[derive(Debug, Default)]
pub struct NullHost {
    now_100ns: u64,
}

impl AmlHost for NullHost {
    fn read_region(&mut self, _space: OpRegionSpace, _addr: u64, _width_bits: u8) -> Result<u64, AmlError> {
        Ok(0)
    }
    fn write_region(&mut self, _space: OpRegionSpace, _addr: u64, _width: u8, _value: u64) -> Result<(), AmlError> {
        Ok(())
    }
    fn read_pci(&mut self, _loc: PciLoc, _offset: u16, _width_bits: u8) -> Result<u64, AmlError> {
        Ok(0)
    }
    fn write_pci(&mut self, _loc: PciLoc, _offset: u16, _width: u8, _value: u64) -> Result<(), AmlError> {
        Ok(())
    }
    fn handles(&self, _space: OpRegionSpace) -> bool {
        true
    }
    fn stall_us(&mut self, us: u64) {
        self.now_100ns = self.now_100ns.saturating_add(us.saturating_mul(10));
    }
    fn sleep_ms(&mut self, ms: u64) {
        self.now_100ns = self.now_100ns.saturating_add(ms.saturating_mul(10_000));
    }
    fn timer_100ns(&mut self) -> u64 {
        self.now_100ns
    }
}

/// One PCI interrupt routing entry from `_PRT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrtEntry {
    pub device: u16,
    pub pin: u8,
    pub source: Option<String>,
    pub gsi: u32,
}

/// Summary of one ACPI `Device` discovered in the namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpiDevice {
    pub path: String,
    pub hid: Option<String>,
    pub cid: Vec<String>,
    pub uid: Option<String>,
    pub adr: Option<u64>,
    /// ACPI `_STA` bitmask (defaults to `0x0f` when `_STA` is absent).
    pub sta: u32,
    pub crs: Vec<CrsResource>,
    pub deps: Vec<String>,
    pub pr0: Vec<String>,
}

impl AcpiDevice {
    /// Returns `true` if `_STA` reports the device as present (bit 0).
    #[must_use]
    pub const fn is_present(&self) -> bool {
        self.sta & 0x01 != 0
    }
}

/// `_OSC` UUID 0811B06E-4A27-44F9-8D60-3CBBC22E7B48 (platform-wide), as the
/// buffer firmware compares against.
const OSC_PLATFORM: [u8; 16] = [
    0x6e, 0xb0, 0x11, 0x08, 0x27, 0x4a, 0xf9, 0x44, 0x8d, 0x60, 0x3c, 0xbb, 0xc2, 0x2e, 0x7b, 0x48,
];
/// `_OSC` UUID 33DB4D5B-1FF7-401C-9657-7441C03DD766 (PCI host bridge).
const OSC_PCI: [u8; 16] = [
    0x5b, 0x4d, 0xdb, 0x33, 0xf7, 0x1f, 0x1c, 0x40, 0x96, 0x57, 0x74, 0x41, 0xc0, 0x3d, 0xd7, 0x66,
];
/// PCI `_OSC` Support field: bit 0 extended config space, bit 3 segment groups.
const OSC_PCI_SUPPORT: u32 = 0x9;

/// What the OS tells firmware at start-up.
#[derive(Debug, Clone, Copy, Default)]
pub struct InitOptions {
    /// The argument to `\_PIC` (0 PIC, 1 APIC, 2 SAPIC), or `None` where the
    /// platform has no such notion (arm64).
    pub pic_mode: Option<u64>,
}

/// What [`AmlContext::init_namespace`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InitReport {
    /// `\_PIC` ran.
    pub pic: bool,
    /// Scopes `_REG` was called in.
    pub reg: usize,
    /// `_INI` methods that ran.
    pub ini: usize,
    /// Each `_OSC` that answered: its parent and the reply's status DWORD
    /// (bit 1 failure, 2 unrecognised UUID, 3 unrecognised revision,
    /// 4 capabilities masked).
    pub osc: Vec<(String, u32)>,
}

fn space_byte(s: OpRegionSpace) -> u8 {
    match s {
        OpRegionSpace::SystemMemory => 0,
        OpRegionSpace::SystemIo => 1,
        OpRegionSpace::PciConfig => 2,
        OpRegionSpace::EmbeddedControl => 3,
        OpRegionSpace::Smbus => 4,
        OpRegionSpace::SystemCmos => 5,
        OpRegionSpace::PciBarTarget => 6,
        OpRegionSpace::Ipmi => 7,
        OpRegionSpace::GeneralPurposeIo => 8,
        OpRegionSpace::GenericSerialBus => 9,
        OpRegionSpace::Pcc => 0x0a,
        OpRegionSpace::Oem(b) => b,
    }
}

/// The scope a name lives in: `\_SB_.PCI0.FOO` -> `\_SB_.PCI0`; `\FOO` -> `\`.
pub(crate) fn parent_path(path: &str) -> &str {
    match path.rfind('.') {
        Some(i) => &path[..i],
        None => "\\",
    }
}

/// ACPI AML namespace and evaluator.
#[derive(Debug, Default)]
pub struct AmlContext {
    ns: BTreeMap<String, AmlObject>,
    unresolved: Vec<String>,
    errors: Vec<(String, AmlError)>,
}

/// What the interpreter tells firmware about the OS (`\_OS_`).
const OS_NAME: &str = "Microsoft Windows NT";

/// The strings `_OSI` answers true to: what Windows-tested firmware looks
/// for, and the optional-feature names. Not "Linux" or "Plan 9": no firmware
/// is tested against them.
const OSI_SUPPORTED: &[&str] = &[
    "Windows 2001",
    "Windows 2001 SP1",
    "Windows 2001 SP2",
    "Windows 2001.1",
    "Windows 2006",
    "Windows 2006 SP1",
    "Windows 2006 SP2",
    "Windows 2006.1",
    "Windows 2009",
    "Windows 2012",
    "Windows 2013",
    "Windows 2015",
    "Windows 2016",
    "Windows 2017",
    "Windows 2017.2",
    "Windows 2018",
    "Windows 2018.2",
    "Windows 2019",
    "Windows 2020",
    "Windows 2021",
    "Windows 2022",
    "Module Device",
    "Processor Device",
    "3.0 _SCP Extensions",
    "Processor Aggregator Device",
    "Extended Address Space Descriptor",
];

impl AmlContext {
    #[must_use]
    pub fn new() -> Self {
        let mut ctx = Self {
            ns: BTreeMap::new(),
            unresolved: Vec::new(),
            errors: Vec::new(),
        };
        ctx.ns
            .insert(String::from("\\_REV"), AmlObject::Value(Value::Integer(2)));
        ctx.ns.insert(
            String::from("\\_OS_"),
            AmlObject::Value(Value::String(String::from(OS_NAME))),
        );
        ctx.ns.insert(String::from("\\_OSI"), AmlObject::Builtin(Builtin::Osi));
        ctx
    }

    /// Whether `_OSI(name)` is true.
    #[must_use]
    pub fn osi_supported(name: &str) -> bool {
        OSI_SUPPORTED.contains(&name)
    }

    pub(crate) fn note_error(&mut self, path: &str, e: AmlError) {
        if !self.errors.iter().any(|(p, x)| p == path && *x == e) {
            self.errors.push((String::from(path), e));
        }
    }

    /// Everything that went wrong loading or evaluating, with where: a table
    /// that stopped parsing, a method that failed. A namespace with
    /// entries here may be missing devices.
    #[must_use]
    pub fn errors(&self) -> &[(String, AmlError)] {
        &self.errors
    }

    pub(crate) fn insert(&mut self, path: String, obj: AmlObject) {
        self.ns.insert(path, obj);
    }

    pub(crate) fn record_unresolved(&mut self, path: &str) {
        if !self.unresolved.iter().any(|u| u == path) {
            self.unresolved.push(String::from(path));
        }
    }

    /// Every unresolved firmware reference encountered during evaluation.
    #[must_use]
    pub fn unresolved_refs(&self) -> &[String] {
        &self.unresolved
    }

    /// Number of named objects currently loaded in the namespace.
    #[must_use]
    pub fn len(&self) -> usize {
        self.ns.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ns.is_empty()
    }

    #[must_use]
    pub fn get(&self, path: &str) -> Option<&AmlObject> {
        self.ns.get(path)
    }

    /// Iterates all loaded `(path, object)` pairs.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &AmlObject)> {
        self.ns.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Loads a DSDT or SSDT table (including its 36-byte ACPI SDT header).
    pub fn load_table(&mut self, table_bytes: &[u8]) -> Result<(), AmlError> {
        if table_bytes.len() < 36 {
            return Err(AmlError::BadTable);
        }
        let sig = &table_bytes[0..4];
        if sig != b"DSDT" && sig != b"SSDT" {
            return Err(AmlError::BadTable);
        }
        let len = u32::from_le_bytes(table_bytes[4..8].try_into().map_err(|_| AmlError::BadTable)?) as usize;
        if len < 36 || len > table_bytes.len() {
            return Err(AmlError::BadTable);
        }
        let r = parser::load_term_list(self, "\\", &table_bytes[36..len], 0);
        if let Err(e) = r {
            self.note_error(&format!("{} table", String::from_utf8_lossy(sig)), e);
        }
        r
    }

    /// Loads raw AML bytecode (without the 36-byte SDT header).
    pub fn load_aml(&mut self, aml_bytes: &[u8]) -> Result<(), AmlError> {
        let r = parser::load_term_list(self, "\\", aml_bytes, 0);
        if let Err(e) = r {
            self.note_error("aml", e);
        }
        r
    }

    pub(crate) fn lookup_path(&self, scope: &str, name: &parser::RawName) -> Option<String> {
        if name.root || name.parents > 0 || name.segs.len() > 1 {
            let p = name.resolve_in(scope);
            return self.ns.contains_key(&p).then_some(p);
        }
        // Single-segment relative name searches upward toward root (ACPI §5.3).
        let seg = core::str::from_utf8(name.segs.first()?).ok()?;
        let mut parts: Vec<&str> = scope
            .trim_start_matches('\\')
            .split('.')
            .filter(|s| !s.is_empty())
            .collect();
        loop {
            let mut candidate = String::from("\\");
            for p in &parts {
                candidate.push_str(p);
                candidate.push('.');
            }
            candidate.push_str(seg);
            if self.ns.contains_key(&candidate) {
                return Some(candidate);
            }
            if parts.is_empty() {
                return None;
            }
            parts.pop();
        }
    }

    /// Evaluates a named object or method at `path`.
    pub fn eval(&mut self, path: &str, args: &[Value], host: &mut dyn AmlHost) -> Result<Value, AmlError> {
        let obj = self.ns.get(path).cloned().ok_or(AmlError::NotFound)?;
        match obj {
            AmlObject::Value(v) => Ok(v),
            AmlObject::Alias(target) => self.eval(&target, args, host),
            AmlObject::Method { scope, body, .. } => eval::eval_method(self, &scope, &body, args, host),
            _ => Ok(Value::Integer(0)),
        }
    }

    /// Extracts `(SLP_TYPa, SLP_TYPb)` from `\_S5` (or `\_S5_`) for ACPI
    /// power-off.
    pub fn s5_sleep_types(&mut self, host: &mut dyn AmlHost) -> Option<(u8, u8)> {
        let val = self
            .eval("\\_S5_", &[], host)
            .or_else(|_| self.eval("\\_S5", &[], host))
            .ok()?;
        if let Value::Package(elems) = val {
            #[allow(clippy::cast_possible_truncation)]
            let a = elems.first()?.as_int() as u8;
            #[allow(clippy::cast_possible_truncation)]
            let b = elems.get(1).map_or(a, |v| v.as_int() as u8);
            return Some((a, b));
        }
        None
    }

    /// Evaluates `_PRT` on a PCI host bridge `bridge_path` (e.g. `\_SB.PCI0`).
    pub fn pci_routing_table(&mut self, bridge_path: &str, host: &mut dyn AmlHost) -> Vec<PrtEntry> {
        let mut out = Vec::new();
        let prt_path = format!("{bridge_path}._PRT");
        let Ok(Value::Package(rows)) = self.eval(&prt_path, &[], host) else {
            return out;
        };
        for row in rows {
            let Value::Package(cols) = row else { continue };
            if cols.len() < 4 {
                continue;
            }
            #[allow(clippy::cast_possible_truncation)]
            let device = (cols[0].as_int() >> 16) as u16;
            #[allow(clippy::cast_possible_truncation)]
            let pin = cols[1].as_int() as u8;
            let source = match &cols[2] {
                Value::NameRef(s) => Some(s.clone()),
                Value::String(s) if !s.is_empty() => Some(s.clone()),
                _ => None,
            };
            #[allow(clippy::cast_possible_truncation)]
            let gsi = cols[3].as_int() as u32;
            out.push(PrtEntry {
                device,
                pin,
                source,
                gsi,
            });
        }
        out
    }

    /// Enumerates every `Device` in the namespace and evaluates its metadata
    /// (`_HID`, `_CID`, `_UID`, `_ADR`, `_STA`, `_CRS`, `_DEP`, `_PR0`).
    pub fn devices(&mut self, host: &mut dyn AmlHost) -> Vec<AcpiDevice> {
        let dev_paths: Vec<String> = self
            .ns
            .iter()
            .filter(|(_, v)| matches!(v, AmlObject::Device))
            .map(|(k, _)| k.clone())
            .collect();

        let mut out = Vec::with_capacity(dev_paths.len());
        for path in dev_paths {
            let hid = self.eval_opt(&format!("{path}._HID"), host).and_then(|v| v.as_hid());
            let mut cid = Vec::new();
            match self.eval_opt(&format!("{path}._CID"), host) {
                Some(Value::Package(items)) => {
                    for item in items {
                        if let Some(h) = item.as_hid() {
                            cid.push(h);
                        }
                    }
                }
                Some(other) => {
                    if let Some(h) = other.as_hid() {
                        cid.push(h);
                    }
                }
                None => {}
            }
            let uid = self.eval_opt(&format!("{path}._UID"), host).map(|v| match v {
                Value::String(s) => s,
                other => format!("{}", other.as_int()),
            });
            let adr = self.eval_opt(&format!("{path}._ADR"), host).map(|v| v.as_int());
            // No `_STA` means present and working; one that fails is noted
            // and treated the same, so a bug here cannot hide a device.
            #[allow(clippy::cast_possible_truncation)]
            let sta = self
                .eval_opt(&format!("{path}._STA"), host)
                .map_or(0x0f, |v| v.as_int() as u32);
            let crs = match self.eval_opt(&format!("{path}._CRS"), host) {
                Some(Value::Buffer(buf)) => parse_crs(&buf),
                _ => Vec::new(),
            };
            let deps = self.eval_name_list(&format!("{path}._DEP"), host);
            let pr0 = self.eval_name_list(&format!("{path}._PR0"), host);

            out.push(AcpiDevice {
                path,
                hid,
                cid,
                uid,
                adr,
                sta,
                crs,
                deps,
                pr0,
            });
        }
        out
    }

    /// Evaluates `path`; `None` if it does not exist. Any other failure is
    /// recorded in [`errors`](Self::errors) and also gives `None`.
    fn eval_opt(&mut self, path: &str, host: &mut dyn AmlHost) -> Option<Value> {
        match self.eval(path, &[], host) {
            Ok(v) => Some(v),
            Err(AmlError::NotFound) => None,
            Err(e) => {
                self.note_error(path, e);
                None
            }
        }
    }

    /// Calls `\_OSC`-style method `path._OSC` (ACPI 6.5 §6.2.11): `uuid` in
    /// its buffer byte order, `dwords` the capability buffer (the first is
    /// the status/query DWORD). Returns the DWORDs the firmware answered
    /// with.
    pub fn osc(
        &mut self,
        path: &str,
        uuid: [u8; 16],
        revision: u64,
        dwords: &[u32],
        host: &mut dyn AmlHost,
    ) -> Result<Vec<u32>, AmlError> {
        let mut buf = Vec::with_capacity(dwords.len() * 4);
        for d in dwords {
            buf.extend_from_slice(&d.to_le_bytes());
        }
        let args = [
            Value::Buffer(uuid.to_vec()),
            Value::Integer(revision),
            Value::Integer(dwords.len() as u64),
            Value::Buffer(buf),
        ];
        match self.eval(&format!("{path}._OSC"), &args, host)? {
            Value::Buffer(b) => Ok(b.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect()),
            _ => Err(AmlError::BadReturn),
        }
    }

    /// Does what an OS does once the tables are loaded and before it uses
    /// any device (ACPI 6.5 §6.5, §6.3.7): `_PIC`, `_OSC` negotiation,
    /// `_REG(space, 1)` for the spaces the host serves, then `_INI` through
    /// the tree. Failures are recorded in [`errors`](Self::errors).
    pub fn init_namespace(&mut self, opts: &InitOptions, host: &mut dyn AmlHost) -> InitReport {
        let mut rep = InitReport::default();

        if let Some(mode) = opts.pic_mode
            && self.is_method("\\_PIC")
        {
            match self.eval("\\_PIC", &[Value::Integer(mode)], host) {
                Ok(_) => rep.pic = true,
                Err(e) => self.note_error("\\_PIC", e),
            }
        }

        // Operating-system capabilities: claim none beyond the ones we run.
        let mut bridges = Vec::new();
        for path in self.device_paths() {
            let mut ids: Vec<String> = Vec::new();
            ids.extend(self.eval_opt(&format!("{path}._HID"), host).and_then(|v| v.as_hid()));
            if let Some(Value::Package(items)) = self.eval_opt(&format!("{path}._CID"), host) {
                ids.extend(items.iter().filter_map(Value::as_hid));
            }
            if ids.iter().any(|h| h == "PNP0A08" || h == "PNP0A03") {
                bridges.push(path);
            }
        }
        let mut oscs = vec![(String::from("\\_SB_"), OSC_PLATFORM, 1u64, vec![0u32, 0])];
        for b in bridges {
            // Support: extended config space, PCI segment groups. Control: none.
            oscs.push((b, OSC_PCI, 1, vec![0, OSC_PCI_SUPPORT, 0]));
        }
        for (path, uuid, rev, dwords) in oscs {
            if !self.is_method(&format!("{path}._OSC")) {
                continue;
            }
            match self.osc(&path, uuid, rev, &dwords, host) {
                Ok(reply) => rep.osc.push((path, reply.first().copied().unwrap_or(0))),
                Err(e) => self.note_error(&format!("{path}._OSC"), e),
            }
        }

        // `_REG`: the spaces every OS serves without being asked.
        let mut regs: Vec<(String, u8)> = Vec::new();
        for (path, obj) in &self.ns {
            if let AmlObject::OpRegion { space, .. } = obj
                && matches!(
                    space,
                    OpRegionSpace::SystemMemory | OpRegionSpace::SystemIo | OpRegionSpace::PciConfig
                )
                && host.handles(*space)
            {
                let key = (String::from(parent_path(path)), space_byte(*space));
                if !regs.contains(&key) {
                    regs.push(key);
                }
            }
        }
        for (scope, space) in regs {
            let m = if scope == "\\" {
                String::from("\\_REG")
            } else {
                format!("{scope}._REG")
            };
            if self.is_method(&m) {
                match self.eval(&m, &[Value::Integer(u64::from(space)), Value::Integer(1)], host) {
                    Ok(_) => rep.reg += 1,
                    Err(e) => self.note_error(&m, e),
                }
            }
        }

        // `_INI`: `\_SB_` first, then each present device, parents before
        // children. A device that is neither present nor functioning hides
        // its subtree.
        if self.is_method("\\_SB_._INI") {
            match self.eval("\\_SB_._INI", &[], host) {
                Ok(_) => rep.ini += 1,
                Err(e) => self.note_error("\\_SB_._INI", e),
            }
        }
        let mut hidden: Vec<String> = Vec::new();
        for path in self.device_paths() {
            if hidden.iter().any(|h| path.starts_with(&format!("{h}."))) {
                continue;
            }
            let sta = self
                .eval_opt(&format!("{path}._STA"), host)
                .map_or(0x0f, |v| v.as_int());
            if sta & 0x09 == 0 {
                hidden.push(path);
                continue;
            }
            let ini = format!("{path}._INI");
            if self.is_method(&ini) {
                match self.eval(&ini, &[], host) {
                    Ok(_) => rep.ini += 1,
                    Err(e) => self.note_error(&ini, e),
                }
            }
        }
        rep
    }

    fn is_method(&self, path: &str) -> bool {
        matches!(self.ns.get(path), Some(AmlObject::Method { .. }))
    }

    fn device_paths(&self) -> Vec<String> {
        self.ns
            .iter()
            .filter(|(_, v)| matches!(v, AmlObject::Device))
            .map(|(k, _)| k.clone())
            .collect()
    }

    fn eval_name_list(&mut self, path: &str, host: &mut dyn AmlHost) -> Vec<String> {
        let Ok(Value::Package(items)) = self.eval(path, &[], host) else {
            return Vec::new();
        };
        items
            .into_iter()
            .filter_map(|v| match v {
                Value::NameRef(s) | Value::String(s) => Some(s),
                _ => None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn decode_known_eisa_ids() {
        assert_eq!(decode_eisa_id(0x080a_d041), "PNP0A08");
        assert_eq!(decode_eisa_id(0x100d_d041), "PNP0D10");
        assert_eq!(decode_eisa_id(0x030a_d041), "PNP0A03");
    }

    #[test]
    fn loads_all_four_real_acpi_corpora() {
        let corpus = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../oracle/acpi-corpus");

        // 1. QEMU q35: must find PCI0 (PNP0A08), _S5, and _PRT.
        let mut q35 = AmlContext::new();
        q35.load_table(&std::fs::read(corpus.join("qemu-q35/DSDT.dat")).unwrap())
            .expect("q35 DSDT");
        let mut host = NullHost::default();
        assert!(q35.s5_sleep_types(&mut host).is_some(), "q35 must define \\_S5");
        let q35_devs = q35.devices(&mut host);
        assert!(
            q35_devs
                .iter()
                .any(|d| d.hid.as_deref() == Some("PNP0A08") || d.cid.iter().any(|c| c == "PNP0A08")),
            "q35 must expose PCIe host bridge PNP0A08"
        );
        let q35_prt = q35.pci_routing_table("\\_SB_.PCI0", &mut host);
        assert!(!q35_prt.is_empty(), "q35 PCI0 must have _PRT entries");

        // 2. QEMU virt (arm64): must find PCI0 (PNP0A08) and PL011 UART.
        let mut virt = AmlContext::new();
        virt.load_table(&std::fs::read(corpus.join("qemu-virt/DSDT.dat")).unwrap())
            .expect("virt DSDT");
        let virt_devs = virt.devices(&mut host);
        assert!(
            virt_devs.iter().any(|d| d.hid.as_deref() == Some("PNP0A08")),
            "qemu-virt must expose PNP0A08"
        );
        assert!(
            virt_devs.iter().any(|d| d.hid.as_deref() == Some("ARMH0011")),
            "qemu-virt must expose PL011 ARMH0011"
        );

        // 3. Orange Pi 6 Plus: DSDT + SSDT1 + SSDT2, OpRegions, ACPI xHCI (PNP0D10).
        let mut opi = AmlContext::new();
        for f in ["DSDT.dat", "SSDT1.dat", "SSDT2.dat"] {
            opi.load_table(&std::fs::read(corpus.join("opi6p").join(f)).unwrap())
                .expect("opi6p table");
        }
        let opi_devs = opi.devices(&mut host);
        let xhci_count = opi_devs
            .iter()
            .filter(|d| d.hid.as_deref() == Some("PNP0D10") || d.cid.iter().any(|c| c == "PNP0D10"))
            .count();
        assert!(xhci_count >= 1, "opi6p must expose ACPI xHCI PNP0D10 devices");
        // Verify DBG2 console \_SB.COM2 (MMIO 0x040d_0000) resolves its IRQ via AML _CRS.
        let com2 = opi_devs
            .iter()
            .find(|d| {
                d.path.rsplit('.').next() == Some("COM2")
                    || d.crs
                        .iter()
                        .any(|r| matches!(r, CrsResource::Mmio { base: 0x040d_0000, .. }))
            })
            .expect("opi6p must expose COM2 UART device in AML");
        assert!(
            com2.crs
                .iter()
                .any(|r| matches!(r, CrsResource::Irq { gsi, .. } if *gsi >= 32)),
            "opi6p COM2 must expose a GIC SPI IRQ in _CRS, got {:?}",
            com2.crs
        );
        let regions = opi
            .iter()
            .filter(|(_, o)| matches!(o, AmlObject::OpRegion { .. }))
            .count();
        assert!(regions >= 10, "opi6p must expose OperationRegions");

        // 4. Ryzen 9 7900X / X870E: 471 KiB DSDT + all 15 SSDTs!
        let mut ryzen = AmlContext::new();
        ryzen
            .load_table(&std::fs::read(corpus.join("ryzen-x870e/DSDT.dat")).unwrap())
            .expect("ryzen DSDT");
        for i in 1..=15 {
            let p = corpus.join(format!("ryzen-x870e/SSDT{i}.dat"));
            ryzen.load_table(&std::fs::read(p).unwrap()).expect("ryzen SSDT");
        }
        let ryzen_devs = ryzen.devices(&mut host);
        assert!(ryzen_devs.len() > 20, "ryzen must load dozens of ACPI devices");
        assert!(ryzen.s5_sleep_types(&mut host).is_some(), "ryzen must define \\_S5");
    }

    #[test]
    fn evaluates_pcc_opregion_and_method() {
        struct RecordingHost {
            last_write: Option<(OpRegionSpace, u64, u8, u64)>,
        }
        impl AmlHost for RecordingHost {
            fn read_region(&mut self, space: OpRegionSpace, offset: u64, _width: u8) -> Result<u64, AmlError> {
                Ok(if space == OpRegionSpace::Pcc && offset == 0x04 {
                    0x2a
                } else {
                    0
                })
            }
            fn write_region(
                &mut self,
                space: OpRegionSpace,
                offset: u64,
                width: u8,
                value: u64,
            ) -> Result<(), AmlError> {
                self.last_write = Some((space, offset, width, value));
                Ok(())
            }
            fn read_pci(&mut self, _: PciLoc, _: u16, _: u8) -> Result<u64, AmlError> {
                Err(AmlError::RegionUnsupported)
            }
            fn write_pci(&mut self, _: PciLoc, _: u16, _: u8, _: u64) -> Result<(), AmlError> {
                Err(AmlError::RegionUnsupported)
            }
            fn handles(&self, _: OpRegionSpace) -> bool {
                true
            }
            fn stall_us(&mut self, _: u64) {}
            fn sleep_ms(&mut self, _: u64) {}
            fn timer_100ns(&mut self) -> u64 {
                0
            }
        }

        // AML: OperationRegion(PCC0, 0x0A, 0x00, 0x10)
        //      Field(PCC0, DWordAcc, NoLock, Preserve) { Offset(4), CMD0, 32 }
        //      Method(TEST, 1, NotSerialized) { Store(Add(CMD0, Arg0), CMD0); Return(CMD0) }
        let aml: &[u8] = &[
            // OpRegion(PCC0, Pcc=0x0a, 0, 0x10)
            0x5b, 0x80, b'P', b'C', b'C', b'0', 0x0a, 0x00, 0x0a, 0x10,
            // Field(PCC0, DWordAcc=3) { Reserved(32 bits), CMD0 (32 bits) }
            0x5b, 0x81, 0x0d, b'P', b'C', b'C', b'0', 0x03, 0x00, 0x20, b'C', b'M', b'D', b'0', 0x20,
            // Method(TEST, 1) { Add(CMD0, Arg0, CMD0); Return(CMD0) }
            0x14, 0x15, b'T', b'E', b'S', b'T', 0x01, 0x72, b'C', b'M', b'D', b'0', 0x68, b'C', b'M', b'D', b'0', 0xa4,
            b'C', b'M', b'D', b'0',
        ];
        let mut ctx = AmlContext::new();
        ctx.load_aml(aml).expect("load synthetic PCC AML");
        let mut host = RecordingHost { last_write: None };
        let res = ctx.eval("\\TEST", &[Value::Integer(8)], &mut host).expect("eval TEST");
        assert_eq!(res, Value::Integer(0x2a));
        assert_eq!(host.last_write, Some((OpRegionSpace::Pcc, 4, 32, 0x2a + 8)));
    }

    #[test]
    fn fuzz_malformed_aml_never_panics() {
        let mut rng = 0xdead_beef_cafe_babeu64;
        let mut next_u8 = || -> u8 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            #[allow(clippy::cast_possible_truncation)]
            let b = (rng & 0xff) as u8;
            b
        };
        let mut host = NullHost::default();
        for _ in 0..2000 {
            let len = usize::from(next_u8() & 0x7f);
            let mut bytes = Vec::with_capacity(len);
            for _ in 0..len {
                bytes.push(next_u8());
            }
            let mut ctx = AmlContext::new();
            let _ = ctx.load_aml(&bytes);
            let _ = ctx.devices(&mut host);
            let _ = parse_crs(&bytes);
        }
    }
}

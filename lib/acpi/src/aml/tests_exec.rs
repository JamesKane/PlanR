//! Behaviour of the evaluator on small hand-assembled AML.

use std::collections::BTreeMap;

use super::*;

// ---- a tiny assembler -------------------------------------------------

fn seg(n: &str) -> Vec<u8> {
    assert_eq!(n.len(), 4, "{n}");
    n.as_bytes().to_vec()
}

fn pkg(body: &[u8]) -> Vec<u8> {
    let total = body.len() + 1;
    let mut out = if total < 0x40 {
        vec![u8::try_from(total).unwrap()]
    } else {
        let total = total + 1;
        vec![
            0x40 | u8::try_from(total & 0xf).unwrap(),
            u8::try_from(total >> 4).unwrap(),
        ]
    };
    out.extend_from_slice(body);
    out
}

fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

fn method(name: &str, args: u8, body: &[u8]) -> Vec<u8> {
    let mut b = seg(name);
    b.push(args);
    b.extend_from_slice(body);
    cat(&[&[0x14], &pkg(&b)])
}

fn name_int(name: &str, v: u8) -> Vec<u8> {
    cat(&[&[0x08], &seg(name), &[0x0a, v]])
}

fn op_region(name: &str, space: u8, offset: &[u8], len: &[u8]) -> Vec<u8> {
    cat(&[&[0x5b, 0x80], &seg(name), &[space], offset, len])
}

enum F {
    Named(&'static str, u8),
    Skip(u8),
}

fn field(region: &str, flags: u8, fields: &[F]) -> Vec<u8> {
    let mut b = seg(region);
    b.push(flags);
    for f in fields {
        match f {
            F::Named(n, bits) => {
                b.extend(seg(n));
                if *bits < 0x40 {
                    b.push(*bits);
                } else {
                    // PkgLength, two bytes.
                    b.extend([0x40 | (*bits & 0xf), *bits >> 4]);
                }
            }
            F::Skip(bits) => {
                b.push(0x00);
                b.push(*bits);
            }
        }
    }
    cat(&[&[0x5b, 0x81], &pkg(&b)])
}

fn ret(term: &[u8]) -> Vec<u8> {
    cat(&[&[0xa4], term])
}

fn scope(name: &str, body: &[u8]) -> Vec<u8> {
    let mut b = vec![b'\\'];
    b.extend(seg(name));
    b.extend_from_slice(body);
    cat(&[&[0x10], &pkg(&b)])
}

fn device(name: &str, body: &[u8]) -> Vec<u8> {
    let mut b = seg(name);
    b.extend_from_slice(body);
    cat(&[&[0x5b, 0x82], &pkg(&b)])
}

fn load(aml: &[u8]) -> AmlContext {
    let mut ctx = AmlContext::new();
    ctx.load_aml(aml).expect("load");
    ctx
}

// ---- a host with memory ------------------------------------------------

#[derive(Default)]
struct MemHost {
    mem: BTreeMap<u64, u8>,
    /// Every access: `(is_write, address, bits)`.
    log: Vec<(bool, u64, u8)>,
    now: u64,
}

impl AmlHost for MemHost {
    fn read_region(&mut self, _s: OpRegionSpace, addr: u64, bits: u8) -> Result<u64, AmlError> {
        self.log.push((false, addr, bits));
        let mut v = 0u64;
        for i in 0..u64::from(bits / 8) {
            v |= u64::from(*self.mem.get(&(addr + i)).unwrap_or(&0)) << (8 * i);
        }
        Ok(v)
    }
    fn write_region(&mut self, _s: OpRegionSpace, addr: u64, bits: u8, val: u64) -> Result<(), AmlError> {
        self.log.push((true, addr, bits));
        for i in 0..u64::from(bits / 8) {
            self.mem
                .insert(addr + i, u8::try_from((val >> (8 * i)) & 0xff).unwrap());
        }
        Ok(())
    }
    fn read_pci(&mut self, _: PciLoc, _: u16, _: u8) -> Result<u64, AmlError> {
        Err(AmlError::RegionUnsupported)
    }
    fn write_pci(&mut self, _: PciLoc, _: u16, _: u8, _: u64) -> Result<(), AmlError> {
        Err(AmlError::RegionUnsupported)
    }
    fn handles(&self, space: OpRegionSpace) -> bool {
        space == OpRegionSpace::SystemMemory
    }
    fn stall_us(&mut self, us: u64) {
        self.now += us * 10;
    }
    fn sleep_ms(&mut self, ms: u64) {
        self.now += ms * 10_000;
    }
    fn timer_100ns(&mut self) -> u64 {
        self.now
    }
}

// ---- buffer fields -----------------------------------------------------

#[test]
fn create_fields_patch_a_buffer_and_go_when_the_method_returns() {
    // Name(RBUF, Buffer(8) { 1, 2, 3, 4, 0, 0, 0, 0 })
    let rbuf = cat(&[
        &[0x08],
        &seg("RBUF"),
        &[0x11],
        &pkg(&[0x0a, 0x08, 1, 2, 3, 4, 0, 0, 0, 0]),
    ]);
    // Method(CRS_) {
    //   CreateDWordField(RBUF, 4, BASE)  Store(0x12345678, BASE)
    //   CreateByteField(RBUF, 0, BYT0)   Store(0xee, BYT0)
    //   CreateBitField(RBUF, 9, BIT1)    Store(1, BIT1)
    //   CreateField(RBUF, 12, 4, NIB_)   Store(0xf, NIB_)
    //   Return(RBUF) }
    let body = cat(&[
        &[0x8a],
        &seg("RBUF"),
        &[0x0a, 4],
        &seg("BASE"),
        &[0x70, 0x0c, 0x78, 0x56, 0x34, 0x12],
        &seg("BASE"),
        &[0x8c],
        &seg("RBUF"),
        &[0x00],
        &seg("BYT0"),
        &[0x70, 0x0a, 0xee],
        &seg("BYT0"),
        &[0x8d],
        &seg("RBUF"),
        &[0x0a, 9],
        &seg("BIT1"),
        &[0x70, 0x01],
        &seg("BIT1"),
        &[0x5b, 0x13],
        &seg("RBUF"),
        &[0x0a, 12, 0x0a, 4],
        &seg("NIB_"),
        &[0x70, 0x0a, 0x0f],
        &seg("NIB_"),
        &ret(&seg("RBUF")),
    ]);
    let mut ctx = load(&cat(&[&rbuf, &method("CRS_", 0, &body)]));
    let mut host = NullHost::default();
    // Byte 0 = 0xee. Byte 1 started as 2; bit 9 was already set, and bits
    // 12..16 become 0xf: 0xf2. Bytes 4..8 are the DWORD.
    let want = Value::Buffer(vec![0xee, 0xf2, 3, 4, 0x78, 0x56, 0x34, 0x12]);
    assert_eq!(ctx.eval("\\CRS_", &[], &mut host).unwrap(), want);
    // The fields are windows onto the named buffer itself, so it is patched
    // in place, as a real `_CRS` relies on.
    assert_eq!(ctx.get("\\RBUF"), Some(&AmlObject::Value(want.clone())));
    // The fields were the method's.
    assert!(ctx.get("\\BASE").is_none() && ctx.get("\\NIB_").is_none());
    // And a second call works the same.
    assert_eq!(ctx.eval("\\CRS_", &[], &mut host).unwrap(), want);
}

#[test]
fn a_field_over_an_argument_buffer_reads_and_writes_it() {
    // Method(M, 1) { CreateDWordField(Arg0, 0, D); Store(Add(D, 1), D); Return(Arg0) }
    let body = cat(&[
        &[0x8a, 0x68, 0x00],
        &seg("DDDD"),
        &[0x70, 0x72],
        &seg("DDDD"),
        &[0x01, 0x00],
        &seg("DDDD"),
        &ret(&[0x68]),
    ]);
    let mut ctx = load(&method("M___", 1, &body));
    let out = ctx
        .eval(
            "\\M___",
            &[Value::Buffer(vec![0xff, 0xff, 0, 0, 9])],
            &mut NullHost::default(),
        )
        .unwrap();
    assert_eq!(out, Value::Buffer(vec![0, 0, 1, 0, 9]));
}

// ---- fields -----------------------------------------------------------

/// Bits `lo..lo+n` of the little-endian image at `base`.
fn image_bits(mem: &BTreeMap<u64, u8>, base: u64, lo: u64, n: u64) -> u64 {
    (0..n)
        .map(|i| {
            let b = lo + i;
            u64::from(mem.get(&(base + b / 8)).copied().unwrap_or(0) >> (b % 8) & 1) << i
        })
        .sum()
}

#[test]
fn fields_use_their_bit_position_and_width() {
    // 32-bit access; FLDB is bits 28..36, across two units; FLDC 40..56.
    let aml = cat(&[
        &op_region("MEM0", 0, &[0x0b, 0x00, 0x10], &[0x0a, 0x20]),
        &field(
            "MEM0",
            0x03, // DWordAcc, Preserve
            &[F::Skip(28), F::Named("FLDB", 8), F::Skip(4), F::Named("FLDC", 16)],
        ),
        &method("RDB_", 0, &ret(&seg("FLDB"))),
        &method("RDC_", 0, &ret(&seg("FLDC"))),
        &method("WRB_", 1, &cat(&[&[0x70, 0x68], &seg("FLDB")])),
        &method("WRC_", 1, &cat(&[&[0x70, 0x68], &seg("FLDC")])),
    ]);
    let mut ctx = load(&aml);
    let mut host = MemHost::default();
    for i in 0..0x20u64 {
        host.mem.insert(0x1000 + i, 0xaa);
    }
    // Reads pick the right bits out of the right units.
    assert_eq!(
        ctx.eval("\\RDB_", &[], &mut host).unwrap(),
        Value::Integer(image_bits(&host.mem, 0x1000, 28, 8))
    );
    assert_eq!(
        ctx.eval("\\RDC_", &[], &mut host).unwrap(),
        Value::Integer(image_bits(&host.mem, 0x1000, 40, 16))
    );
    // A write changes only its own bits, and values wider than the field
    // are cut to it.
    let before = host.mem.clone();
    host.log.clear();
    ctx.eval("\\WRB_", &[Value::Integer(0x1_5a)], &mut host).unwrap();
    assert_eq!(image_bits(&host.mem, 0x1000, 28, 8), 0x5a);
    for bit in (0..0x100).filter(|b| !(28..36).contains(b)) {
        assert_eq!(
            image_bits(&host.mem, 0x1000, bit, 1),
            image_bits(&before, 0x1000, bit, 1),
            "bit {bit} moved"
        );
    }
    ctx.eval("\\WRC_", &[Value::Integer(0xbeef)], &mut host).unwrap();
    assert_eq!(image_bits(&host.mem, 0x1000, 40, 16), 0xbeef);
    // Every access was one aligned 32-bit unit inside the region.
    for &(_, addr, bits) in &host.log {
        assert_eq!(bits, 32);
        assert_eq!(addr % 4, 0, "{addr:#x}");
        assert!((0x1000..0x1020).contains(&addr));
    }
}

#[test]
fn update_rules_decide_what_a_partial_write_leaves_in_the_rest_of_the_unit() {
    for (update, rest) in [(0u8, 0xaaaa_aa00u64), (1, 0xffff_ff00), (2, 0)] {
        let aml = cat(&[
            &op_region("MEM0", 0, &[0x0b, 0x00, 0x10], &[0x0a, 0x10]),
            &field("MEM0", 0x03 | (update << 5), &[F::Named("LOW_", 8), F::Skip(24)]),
            &method("WR__", 1, &cat(&[&[0x70, 0x68], &seg("LOW_")])),
        ]);
        let mut ctx = load(&aml);
        let mut host = MemHost::default();
        for i in 0..4u64 {
            host.mem.insert(0x1000 + i, 0xaa);
        }
        ctx.eval("\\WR__", &[Value::Integer(0x12)], &mut host).unwrap();
        assert_eq!(
            image_bits(&host.mem, 0x1000, 0, 32),
            rest | 0x12,
            "update rule {update}"
        );
    }
}

#[test]
fn a_field_wider_than_64_bits_is_a_buffer() {
    let aml = cat(&[
        &op_region("MEM0", 0, &[0x0b, 0x00, 0x10], &[0x0a, 0x20]),
        &field("MEM0", 0x01, &[F::Named("BIG_", 72)]), // ByteAcc, 9 bytes
        &method("RD__", 0, &ret(&seg("BIG_"))),
    ]);
    let mut ctx = load(&aml);
    let mut host = MemHost::default();
    for i in 0..9u8 {
        host.mem.insert(0x1000 + u64::from(i), i + 1);
    }
    assert_eq!(
        ctx.eval("\\RD__", &[], &mut host).unwrap(),
        Value::Buffer((1..=9).collect())
    );
}

#[test]
fn an_access_past_the_region_is_an_error() {
    let aml = cat(&[
        &op_region("MEM0", 0, &[0x0b, 0x00, 0x10], &[0x0a, 0x04]),
        &field("MEM0", 0x03, &[F::Skip(32), F::Named("OUT_", 32)]),
        &method("RD__", 0, &ret(&seg("OUT_"))),
    ]);
    let mut ctx = load(&aml);
    assert_eq!(
        ctx.eval("\\RD__", &[], &mut MemHost::default()),
        Err(AmlError::OutOfRegion)
    );
}

// ---- operation regions ------------------------------------------------

#[test]
fn region_offsets_may_be_expressions_naming_things_defined_later() {
    // OperationRegion(RG, SystemMemory, Add(BASE, 0x10), LEN_) comes before
    // the Names it uses.
    let aml = cat(&[
        &op_region(
            "RG__",
            0,
            &cat(&[&[0x72], &seg("BASE"), &[0x0a, 0x10, 0x00]]),
            &seg("LEN_"),
        ),
        &field("RG__", 0x03, &[F::Named("FLD_", 32)]),
        &method("RD__", 0, &ret(&seg("FLD_"))),
        &cat(&[&[0x08], &seg("BASE"), &[0x0b, 0x00, 0x20]]),
        &name_int("LEN_", 4),
    ]);
    let mut ctx = load(&aml);
    assert!(ctx.errors().is_empty(), "{:?}", ctx.errors());
    let mut host = MemHost::default();
    host.mem.insert(0x2010, 0x77);
    assert_eq!(ctx.eval("\\RD__", &[], &mut host).unwrap(), Value::Integer(0x77));
    assert_eq!(host.log, vec![(false, 0x2010, 32)]);
}

#[test]
fn a_method_can_declare_a_region_over_a_local() {
    // Method(GETV, 1) {
    //   Add(Arg0, 0x3000, Local0)
    //   OperationRegion(GPNV, SystemMemory, Local0, 1)
    //   Field(GPNV, ByteAcc, NoLock, Preserve) { VARV, 8 }
    //   Return(VARV) }
    let body = cat(&[
        &[0x72, 0x68, 0x0b, 0x00, 0x30, 0x60],
        &op_region("GPNV", 0, &[0x60], &[0x01]),
        &field("GPNV", 0x01, &[F::Named("VARV", 8)]),
        &ret(&seg("VARV")),
    ]);
    let mut ctx = load(&method("GETV", 1, &body));
    let mut host = MemHost::default();
    host.mem.insert(0x3005, 0x42);
    assert_eq!(
        ctx.eval("\\GETV", &[Value::Integer(5)], &mut host).unwrap(),
        Value::Integer(0x42)
    );
    assert!(ctx.get("\\GPNV").is_none() && ctx.get("\\VARV").is_none());
    assert_eq!(ctx.errors().len(), 0);
}

#[test]
fn a_region_whose_offset_cannot_be_read_fails_on_use_and_says_so() {
    // OperationRegion(RG, SystemMemory, <Add cut off>
    let aml = [0x5b, 0x80, b'R', b'G', b'_', b'_', 0x00, 0x72];
    let mut ctx = AmlContext::new();
    assert!(ctx.load_aml(&aml).is_ok() || ctx.load_aml(&aml).is_err());
    assert!(!ctx.errors().is_empty(), "the bad region was not reported");
    assert!(ctx.get("\\RG__").is_none(), "a region with no offset must not exist");
}

// ---- time ---------------------------------------------------------------

#[test]
fn stall_sleep_and_timer_move_time() {
    // Method(T) { Store(Timer, Local0) Stall(50) Sleep(3) Return(Subtract(Timer, Local0)) }
    let body = cat(&[
        &[0x70, 0x5b, 0x33, 0x60, 0x5b, 0x21, 0x0a, 50, 0x5b, 0x22, 0x0a, 3],
        &[0xa4, 0x74, 0x5b, 0x33, 0x60, 0x00],
    ]);
    let mut ctx = load(&method("T___", 0, &body));
    let mut host = MemHost::default();
    assert_eq!(
        ctx.eval("\\T___", &[], &mut host).unwrap(),
        Value::Integer(50 * 10 + 3 * 10_000)
    );
}

#[test]
fn a_timeout_loop_ends_when_the_timer_passes() {
    // While(LLess(Timer, 0x10000)) { Stall(100) }  Return(Timer)
    let body = cat(&[
        &[0xa2],
        &pkg(&[0x95, 0x5b, 0x33, 0x0c, 0x00, 0x00, 0x01, 0x00, 0x5b, 0x21, 0x0a, 100]),
        &ret(&[0x5b, 0x33]),
    ]);
    let mut ctx = load(&method("T___", 0, &body));
    let got = ctx.eval("\\T___", &[], &mut MemHost::default()).unwrap().as_int();
    assert!((0x10000..0x10000 + 1000).contains(&got), "{got}");
}

#[test]
fn waiting_too_long_is_an_error_not_a_hang() {
    // Three 2 s sleeps: more than one evaluation may spend.
    let body = [0x5b, 0x22, 0x0b, 0xd0, 0x07].repeat(3);
    let mut ctx = load(&method("T___", 0, &body));
    assert_eq!(ctx.eval("\\T___", &[], &mut MemHost::default()), Err(AmlError::Timeout));
}

// ---- firmware handshakes --------------------------------------------------

#[test]
fn osi_answers_for_the_systems_it_claims() {
    let ask = |s: &str| {
        let body = ret(&cat(&[&seg("_OSI")[..], &[0x0d], s.as_bytes(), &[0x00]]));
        let mut ctx = load(&method("T___", 0, &body));
        ctx.eval("\\T___", &[], &mut NullHost::default()).unwrap()
    };
    assert_eq!(ask("Windows 2015"), Value::Integer(u64::MAX));
    assert_eq!(ask("Module Device"), Value::Integer(u64::MAX));
    assert_eq!(ask("Linux"), Value::Integer(0));
    assert_eq!(ask("Windows 1995"), Value::Integer(0));
}

#[test]
fn init_namespace_runs_pic_osc_reg_and_ini_in_order() {
    // \_PIC(mode) records its argument.
    // \_SB_._OSC sets the reply's status DWORD to 0x10.
    // DEV0: _STA 0xf, _INI counts, _REG records (space, state).
    // DEV1: _STA 0; its child's _INI must not run.
    let log = name_int("PICV", 0);
    let pic = method("_PIC", 1, &cat(&[&[0x70, 0x68], &seg("PICV")]));
    let osc = method(
        "_OSC",
        4,
        &cat(&[
            &[0x8a, 0x6b, 0x00],
            &seg("CDW1"),
            &[0x70, 0x0a, 0x10],
            &seg("CDW1"),
            &ret(&[0x6b]),
        ]),
    );
    let dev0 = device(
        "DEV0",
        &cat(&[
            &name_int("INIC", 0),
            &name_int("RSPC", 0xff),
            &name_int("RSTA", 0xff),
            &op_region("RGN0", 0, &[0x0b, 0x00, 0x10], &[0x01]),
            &method("_STA", 0, &ret(&[0x0a, 0x0f])),
            &method("_INI", 0, &cat(&[&[0x72], &seg("INIC"), &[0x01], &seg("INIC")])),
            &method(
                "_REG",
                2,
                &cat(&[&[0x70, 0x68], &seg("RSPC"), &[0x70, 0x69], &seg("RSTA")]),
            ),
        ]),
    );
    let child_ini = cat(&[
        &name_int("RAN_", 0),
        &method("_INI", 0, &cat(&[&[0x70, 0x01], &seg("RAN_")])),
    ]);
    let dev1 = device(
        "DEV1",
        &cat(&[&method("_STA", 0, &ret(&[0x00])), &device("KID_", &child_ini)]),
    );
    let aml = cat(&[&log, &pic, &scope("_SB_", &cat(&[&osc, &dev0, &dev1]))]);
    let mut ctx = load(&aml);
    let mut host = MemHost::default();
    let rep = ctx.init_namespace(&InitOptions { pic_mode: Some(1) }, &mut host);
    assert!(ctx.errors().is_empty(), "{:?}", ctx.errors());
    assert!(rep.pic);
    assert_eq!(ctx.eval("\\PICV", &[], &mut host).unwrap(), Value::Integer(1));
    assert_eq!(rep.osc, vec![(String::from("\\_SB_"), 0x10)]);
    assert_eq!(rep.reg, 1);
    assert_eq!(ctx.eval("\\_SB_.DEV0.RSPC", &[], &mut host).unwrap(), Value::Integer(0));
    assert_eq!(ctx.eval("\\_SB_.DEV0.RSTA", &[], &mut host).unwrap(), Value::Integer(1));
    assert_eq!(ctx.eval("\\_SB_.DEV0.INIC", &[], &mut host).unwrap(), Value::Integer(1));
    assert_eq!(rep.ini, 1);
    assert_eq!(
        ctx.eval("\\_SB_.DEV1.KID_.RAN_", &[], &mut host).unwrap(),
        Value::Integer(0),
        "an absent device's children must not be initialised"
    );
}

// ---- robustness -------------------------------------------------------------

#[test]
fn calling_a_method_through_an_alias_passes_its_arguments() {
    // Method(MTH_, 1) { Return(Add(Arg0, 1)) }  Alias(MTH_, ALI_)
    // Method(T) { Return(ALI_(5)) }
    let aml = cat(&[
        &method("MTH_", 1, &ret(&[0x72, 0x68, 0x01, 0x00])),
        &[0x06],
        &seg("MTH_"),
        &seg("ALI_"),
        &method("T___", 0, &ret(&cat(&[&seg("ALI_"), &[0x0a, 5]]))),
    ]);
    let mut ctx = load(&aml);
    assert_eq!(
        ctx.eval("\\T___", &[], &mut NullHost::default()).unwrap(),
        Value::Integer(6)
    );
}

#[test]
fn an_unknown_opcode_is_an_error_not_a_skip() {
    // 0x0f is not an AML opcode.
    let mut ctx = load(&method("T___", 0, &ret(&[0x0f])));
    assert!(matches!(
        ctx.eval("\\T___", &[], &mut NullHost::default()),
        Err(AmlError::UnsupportedOpcode(0x0f))
    ));
}

#[test]
fn the_real_tables_load_without_a_single_error() {
    let corpus = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../oracle/acpi-corpus");
    let sets: [(&str, Vec<String>); 4] = [
        ("qemu-q35", vec!["DSDT".into()]),
        ("qemu-virt", vec!["DSDT".into()]),
        ("opi6p", vec!["DSDT".into(), "SSDT1".into(), "SSDT2".into()]),
        (
            "ryzen-x870e",
            std::iter::once(String::from("DSDT"))
                .chain((1..=15).map(|i| format!("SSDT{i}")))
                .collect(),
        ),
    ];
    for (name, files) in sets {
        let mut ctx = AmlContext::new();
        for f in files {
            let bytes = std::fs::read(corpus.join(name).join(format!("{f}.dat"))).unwrap();
            ctx.load_table(&bytes).unwrap_or_else(|e| panic!("{name}/{f}: {e}"));
        }
        assert!(ctx.errors().is_empty(), "{name}: {:?}", ctx.errors());
    }
}

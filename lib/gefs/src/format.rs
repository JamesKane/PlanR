//! Byte-for-byte on-disk structures and big-endian serializers matching
//! 9front's `sys/src/cmd/gefs/{dat.h,pack.c,blk.c,tree.c}`.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::hash::{blkhash, bufhash};
use crate::io::GefsError;

pub const BLKSZ: usize = 1 << 14; // 16384
pub const BLKSZ_U64: u64 = BLKSZ as u64;

pub const MAGIC: &[u8; 8] = b"gefs9.00";

pub const PTRSZ: usize = 24;
pub const PPTRSZ: usize = 26;
pub const TREESZ: usize = 72; // 4*4 + 4*8 + 24
pub const XDIRSZ: usize = 61; // 8+8+4+1+4+8+8+8+4+4+4
pub const ARENASZ: usize = 32; // 4*8

pub const PIVHDSZ: usize = 10;
pub const LEAFHDSZ: usize = 6;
pub const LOGHDSZ: usize = 36; // 2+2+8+24

pub const BUFSPC: usize = (BLKSZ - PIVHDSZ) / 2; // 8187
pub const PIVSPC: usize = BLKSZ - PIVHDSZ - BUFSPC; // 8187
pub const LEAFSPC: usize = BLKSZ - LEAFHDSZ; // 16378
pub const LOGSPC: usize = BLKSZ - LOGHDSZ; // 16348
pub const LOGSLOP: usize = 40;

pub const KEYMAX: usize = 256;
pub const MAXNAME: usize = KEYMAX - 1 - 9 - 1;

// Initial qid paths created by ream.
pub const QMAINROOT: u64 = 0;
pub const QADMROOT: u64 = 1;
pub const QADMUSER: u64 = 2;
pub const NREAMQID: i64 = 3;

pub const QMAGIC: u64 = 1u64 << 63;
pub const QDUMP: u64 = QMAGIC;
pub const QCTL: u64 = QMAGIC + 1;
pub const QSTATUS: u64 = QMAGIC + 2;

// Snapshot label flags.
pub const LMUT: u32 = 1 << 0;

// Block types (2-byte BE at offset 0 of metadata blocks).
pub const TDAT: u16 = 0;
pub const TPIVOT: u16 = 1;
pub const TLEAF: u16 = 2;
pub const TLOG: u16 = 3;
pub const TDLIST: u16 = 4;
pub const TARENA: u16 = 5;
pub const TSUPER: u16 = 0x6765;

// Key kind prefixes.
pub const KDAT: u8 = 0;
pub const KENT: u8 = 1;
pub const KUP: u8 = 2;
pub const KLABEL: u8 = 3;
pub const KSNAP: u8 = 4;
pub const KDLIST: u8 = 5;
pub const KCONF: u8 = 6;

// B-epsilon message ops.
pub const ONOP: u8 = 0;
pub const OINSERT: u8 = 1;
pub const ODELETE: u8 = 2;
pub const OCLEARB: u8 = 3;
pub const OCLOBBER: u8 = 4;
pub const OWSTAT: u8 = 5;
pub const ORELINK: u8 = 6;
pub const OREPREV: u8 = 7;
pub const OINCREF: u8 = 8;

// Wstat update bitflags.
pub const OWSIZE: u8 = 1 << 0;
pub const OWMODE: u8 = 1 << 1;
pub const OWMTIME: u8 = 1 << 2;
pub const OWATIME: u8 = 1 << 3;
pub const OWUID: u8 = 1 << 4;
pub const OWGID: u8 = 1 << 5;
pub const OWMUID: u8 = 1 << 6;
pub const OWQPATH: u8 = 1 << 7;

// Allocation log opcodes (low 8 bits of 64-bit entry).
pub const LOG_NOP: u64 = 0;
pub const LOG_ALLOC1: u64 = 1;
pub const LOG_FREE1: u64 = 2;
pub const LOG_SYNC: u64 = 3;
pub const LOG_ALLOC: u64 = 4;
pub const LOG_FREE: u64 = 5;

/// 24-byte content-addressed block pointer (`addr`, `hash`, `gen`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bptr {
    pub addr: i64,
    pub hash: u64,
    pub bgen: i64,
}

impl Bptr {
    /// Sentinel empty block pointer (`Zb` in 9front).
    pub const ZERO: Self = Self {
        addr: -1,
        hash: u64::MAX,
        bgen: -1,
    };

    #[must_use]
    pub const fn is_nil(self) -> bool {
        self.addr < 0
    }

    #[must_use]
    pub fn pack(self) -> [u8; PTRSZ] {
        let mut out = [0u8; PTRSZ];
        out[0..8].copy_from_slice(&self.addr.to_be_bytes());
        out[8..16].copy_from_slice(&self.hash.to_be_bytes());
        out[16..24].copy_from_slice(&self.bgen.to_be_bytes());
        out
    }

    pub fn unpack(b: &[u8]) -> Result<Self, GefsError> {
        if b.len() < PTRSZ {
            return Err(GefsError::Corrupt(String::from("short Bptr")));
        }
        Ok(Self {
            addr: i64::from_be_bytes(b[0..8].try_into().expect("8")),
            hash: u64::from_be_bytes(b[8..16].try_into().expect("8")),
            bgen: i64::from_be_bytes(b[16..24].try_into().expect("8")),
        })
    }
}

/// Serialized directory metadata (`Xdir`, 61 bytes on disk).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Xdir {
    pub flag: u64,
    pub qpath: u64,
    pub qvers: u32,
    pub qtype: u8,
    pub mode: u32,
    pub atime: i64,
    pub mtime: i64,
    pub length: u64,
    pub uid: i32,
    pub gid: i32,
    pub muid: i32,
    pub name: String,
}

impl Xdir {
    #[must_use]
    pub fn new(qpath: u64, name: &str, qtype: u8, mode: u32, length: u64) -> Self {
        Self {
            flag: 0,
            qpath,
            qvers: 0,
            qtype,
            mode,
            atime: 0,
            mtime: 0,
            length,
            uid: -1,
            gid: -1,
            muid: 0,
            name: String::from(name),
        }
    }

    #[must_use]
    pub fn pack_val(&self) -> [u8; XDIRSZ] {
        let mut b = [0u8; XDIRSZ];
        b[0..8].copy_from_slice(&self.flag.to_be_bytes());
        b[8..16].copy_from_slice(&self.qpath.to_be_bytes());
        b[16..20].copy_from_slice(&self.qvers.to_be_bytes());
        b[20] = self.qtype;
        b[21..25].copy_from_slice(&self.mode.to_be_bytes());
        b[25..33].copy_from_slice(&self.atime.to_be_bytes());
        b[33..41].copy_from_slice(&self.mtime.to_be_bytes());
        b[41..49].copy_from_slice(&self.length.to_be_bytes());
        b[49..53].copy_from_slice(&self.uid.to_be_bytes());
        b[53..57].copy_from_slice(&self.gid.to_be_bytes());
        b[57..61].copy_from_slice(&self.muid.to_be_bytes());
        b
    }

    pub fn unpack_kv(k: &[u8], v: &[u8]) -> Result<Self, GefsError> {
        if k.len() < 12 || k[0] != KENT || v.len() != XDIRSZ {
            return Err(GefsError::Corrupt(String::from("malformed Kent kv")));
        }
        let (_, name) = unpack_dkey(k)?;
        Ok(Self {
            flag: u64::from_be_bytes(v[0..8].try_into().expect("8")),
            qpath: u64::from_be_bytes(v[8..16].try_into().expect("8")),
            qvers: u32::from_be_bytes(v[16..20].try_into().expect("4")),
            qtype: v[20],
            mode: u32::from_be_bytes(v[21..25].try_into().expect("4")),
            atime: i64::from_be_bytes(v[25..33].try_into().expect("8")),
            mtime: i64::from_be_bytes(v[33..41].try_into().expect("8")),
            length: u64::from_be_bytes(v[41..49].try_into().expect("8")),
            uid: i32::from_be_bytes(v[49..53].try_into().expect("4")),
            gid: i32::from_be_bytes(v[53..57].try_into().expect("4")),
            muid: i32::from_be_bytes(v[57..61].try_into().expect("4")),
            name,
        })
    }
}

/// Snapshot tree descriptor (`Tree`, 72 bytes on disk).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeMeta {
    pub nref: i32,
    pub nlbl: i32,
    pub ht: u32,
    pub flag: u32,
    pub tgen: i64,
    pub pred: i64,
    pub succ: i64,
    pub base: i64,
    pub bp: Bptr,
}

impl TreeMeta {
    #[must_use]
    pub fn pack(&self) -> [u8; TREESZ] {
        let mut b = [0u8; TREESZ];
        b[0..4].copy_from_slice(&self.nref.to_be_bytes());
        b[4..8].copy_from_slice(&self.nlbl.to_be_bytes());
        b[8..12].copy_from_slice(&self.ht.to_be_bytes());
        b[12..16].copy_from_slice(&self.flag.to_be_bytes());
        b[16..24].copy_from_slice(&self.tgen.to_be_bytes());
        b[24..32].copy_from_slice(&self.pred.to_be_bytes());
        b[32..40].copy_from_slice(&self.succ.to_be_bytes());
        b[40..48].copy_from_slice(&self.base.to_be_bytes());
        b[48..72].copy_from_slice(&self.bp.pack());
        b
    }

    pub fn unpack(b: &[u8]) -> Result<Self, GefsError> {
        if b.len() < TREESZ {
            return Err(GefsError::Corrupt(String::from("short Tree")));
        }
        Ok(Self {
            nref: i32::from_be_bytes(b[0..4].try_into().expect("4")),
            nlbl: i32::from_be_bytes(b[4..8].try_into().expect("4")),
            ht: u32::from_be_bytes(b[8..12].try_into().expect("4")),
            flag: u32::from_be_bytes(b[12..16].try_into().expect("4")),
            tgen: i64::from_be_bytes(b[16..24].try_into().expect("8")),
            pred: i64::from_be_bytes(b[24..32].try_into().expect("8")),
            succ: i64::from_be_bytes(b[32..40].try_into().expect("8")),
            base: i64::from_be_bytes(b[40..48].try_into().expect("8")),
            bp: Bptr::unpack(&b[48..72])?,
        })
    }
}

/// Arena header payload (32 bytes at `buf[2..34]` of `Tarena` blocks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArenaMeta {
    pub loghd: Bptr,
    pub size: i64,
    pub used: i64,
}

impl ArenaMeta {
    #[must_use]
    pub fn pack_block(&self) -> [u8; BLKSZ] {
        let mut blk = [0u8; BLKSZ];
        blk[0..2].copy_from_slice(&TARENA.to_be_bytes());
        blk[2..10].copy_from_slice(&self.loghd.addr.to_be_bytes());
        blk[10..18].copy_from_slice(&self.loghd.hash.to_be_bytes());
        blk[18..26].copy_from_slice(&self.size.to_be_bytes());
        blk[26..34].copy_from_slice(&self.used.to_be_bytes());
        blk
    }

    pub fn unpack_block(blk: &[u8; BLKSZ], expect_hash: Option<u64>) -> Result<Self, GefsError> {
        if let Some(xh) = expect_hash {
            let ck = blkhash(blk);
            if ck != xh {
                return Err(GefsError::Corrupt(format!("arena hash mismatch {ck:#x} != {xh:#x}")));
            }
        }
        let ty = u16::from_be_bytes([blk[0], blk[1]]);
        if ty != TARENA {
            return Err(GefsError::Corrupt(format!("expected Tarena, got {ty}")));
        }
        Ok(Self {
            loghd: Bptr {
                addr: i64::from_be_bytes(blk[2..10].try_into().expect("8")),
                hash: u64::from_be_bytes(blk[10..18].try_into().expect("8")),
                bgen: -1,
            },
            size: i64::from_be_bytes(blk[18..26].try_into().expect("8")),
            used: i64::from_be_bytes(blk[26..34].try_into().expect("8")),
        })
    }
}

/// Superblock payload matching `packsb`/`unpacksb` in 9front `pack.c`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Superblock {
    pub blksz: u32,
    pub bufspc: u32,
    pub snap_ht: u32,
    pub snap_bp: Bptr,
    pub snapdl_hd: Bptr,
    pub snapdl_tl: Bptr,
    pub flag: u64,
    pub nextqid: i64,
    pub nextgen: i64,
    pub qgen: i64,
    pub arenabp: Vec<Bptr>,
}

impl Superblock {
    #[must_use]
    pub fn pack(&self) -> [u8; BLKSZ] {
        let mut blk = [0u8; BLKSZ];
        let mut p = 0usize;
        blk[p..p + 8].copy_from_slice(MAGIC);
        p += 8;
        blk[p..p + 4].copy_from_slice(&self.blksz.to_be_bytes());
        p += 4;
        blk[p..p + 4].copy_from_slice(&self.bufspc.to_be_bytes());
        p += 4;
        #[allow(clippy::cast_possible_truncation)]
        blk[p..p + 4].copy_from_slice(&(self.arenabp.len() as u32).to_be_bytes());
        p += 4;
        blk[p..p + 4].copy_from_slice(&self.snap_ht.to_be_bytes());
        p += 4;
        blk[p..p + 8].copy_from_slice(&self.snap_bp.addr.to_be_bytes());
        p += 8;
        blk[p..p + 8].copy_from_slice(&self.snap_bp.hash.to_be_bytes());
        p += 8;
        blk[p..p + 8].copy_from_slice(&self.snapdl_hd.addr.to_be_bytes());
        p += 8;
        blk[p..p + 8].copy_from_slice(&self.snapdl_hd.hash.to_be_bytes());
        p += 8;
        blk[p..p + 8].copy_from_slice(&self.snapdl_tl.addr.to_be_bytes());
        p += 8;
        blk[p..p + 8].copy_from_slice(&self.snapdl_tl.hash.to_be_bytes());
        p += 8;
        blk[p..p + 8].copy_from_slice(&self.flag.to_be_bytes());
        p += 8;
        blk[p..p + 8].copy_from_slice(&self.nextqid.to_be_bytes());
        p += 8;
        blk[p..p + 8].copy_from_slice(&self.nextgen.to_be_bytes());
        p += 8;
        blk[p..p + 8].copy_from_slice(&self.qgen.to_be_bytes());
        p += 8;
        for bp in &self.arenabp {
            blk[p..p + 8].copy_from_slice(&bp.addr.to_be_bytes());
            p += 8;
            blk[p..p + 8].copy_from_slice(&bp.hash.to_be_bytes());
            p += 8;
        }
        let h = bufhash(&blk[..p]);
        blk[p..p + 8].copy_from_slice(&h.to_be_bytes());
        blk
    }

    pub fn unpack(blk: &[u8; BLKSZ]) -> Result<Self, GefsError> {
        if &blk[0..8] != MAGIC {
            return Err(GefsError::BadVersion);
        }
        let mut p = 8usize;
        let blksz = u32::from_be_bytes(blk[p..p + 4].try_into().expect("4"));
        p += 4;
        let bufspc = u32::from_be_bytes(blk[p..p + 4].try_into().expect("4"));
        p += 4;
        let narena = u32::from_be_bytes(blk[p..p + 4].try_into().expect("4")) as usize;
        p += 4;
        if blksz as usize != BLKSZ || narena == 0 || narena >= 256 {
            return Err(GefsError::Corrupt(String::from("invalid superblock geometry")));
        }
        let snap_ht = u32::from_be_bytes(blk[p..p + 4].try_into().expect("4"));
        p += 4;
        let snap_bp = Bptr {
            addr: i64::from_be_bytes(blk[p..p + 8].try_into().expect("8")),
            hash: u64::from_be_bytes(blk[p + 8..p + 16].try_into().expect("8")),
            bgen: -1,
        };
        p += 16;
        let snapdl_hd = Bptr {
            addr: i64::from_be_bytes(blk[p..p + 8].try_into().expect("8")),
            hash: u64::from_be_bytes(blk[p + 8..p + 16].try_into().expect("8")),
            bgen: -1,
        };
        p += 16;
        let snapdl_tl = Bptr {
            addr: i64::from_be_bytes(blk[p..p + 8].try_into().expect("8")),
            hash: u64::from_be_bytes(blk[p + 8..p + 16].try_into().expect("8")),
            bgen: -1,
        };
        p += 16;
        let flag = u64::from_be_bytes(blk[p..p + 8].try_into().expect("8"));
        p += 8;
        let nextqid = i64::from_be_bytes(blk[p..p + 8].try_into().expect("8"));
        p += 8;
        let nextgen = i64::from_be_bytes(blk[p..p + 8].try_into().expect("8"));
        p += 8;
        let qgen = i64::from_be_bytes(blk[p..p + 8].try_into().expect("8"));
        p += 8;

        let mut arenabp = Vec::with_capacity(narena);
        for _ in 0..narena {
            let addr = i64::from_be_bytes(blk[p..p + 8].try_into().expect("8"));
            let hash = u64::from_be_bytes(blk[p + 8..p + 16].try_into().expect("8"));
            p += 16;
            arenabp.push(Bptr { addr, hash, bgen: -1 });
        }
        let expected = bufhash(&blk[..p]);
        let stored = u64::from_be_bytes(blk[p..p + 8].try_into().expect("8"));
        if stored != expected {
            return Err(GefsError::Corrupt(format!(
                "superblock hash mismatch {stored:#x} != {expected:#x}"
            )));
        }
        Ok(Self {
            blksz,
            bufspc,
            snap_ht,
            snap_bp,
            snapdl_hd,
            snapdl_tl,
            flag,
            nextqid,
            nextgen,
            qgen,
            arenabp,
        })
    }
}

// ---------- Key builders matching 9front pack.c ----------

#[must_use]
pub fn pack_dat_key(qpath: u64, off: u64) -> [u8; 17] {
    let mut k = [0u8; 17];
    k[0] = KDAT;
    k[1..9].copy_from_slice(&qpath.to_be_bytes());
    k[9..17].copy_from_slice(&off.to_be_bytes());
    k
}

#[must_use]
pub fn pack_dkey(parent_qid: i64, name: Option<&str>) -> Vec<u8> {
    let mut k = Vec::with_capacity(9 + name.map_or(0, |s| s.len() + 3));
    k.push(KENT);
    k.extend_from_slice(&parent_qid.to_be_bytes());
    if let Some(s) = name {
        #[allow(clippy::cast_possible_truncation)]
        k.extend_from_slice(&(s.len() as u16).to_be_bytes());
        k.extend_from_slice(s.as_bytes());
        k.push(0);
    }
    k
}

pub fn unpack_dkey(k: &[u8]) -> Result<(i64, String), GefsError> {
    if k.len() < 12 || k[0] != KENT {
        return Err(GefsError::Corrupt(String::from("short Kent key")));
    }
    let up = i64::from_be_bytes(k[1..9].try_into().expect("8"));
    let n = u16::from_be_bytes([k[9], k[10]]) as usize;
    if k.len() < 12 + n || k[11 + n] != 0 {
        return Err(GefsError::Corrupt(String::from("unterminated Kent name")));
    }
    let name =
        core::str::from_utf8(&k[11..11 + n]).map_err(|_| GefsError::Corrupt(String::from("non-utf8 Kent name")))?;
    Ok((up, String::from(name)))
}

#[must_use]
pub fn pack_up_key(qid: u64) -> [u8; 9] {
    let mut k = [0u8; 9];
    k[0] = KUP;
    k[1..9].copy_from_slice(&qid.to_be_bytes());
    k
}

#[must_use]
pub fn pack_label_key(label: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(1 + label.len());
    k.push(KLABEL);
    k.extend_from_slice(label.as_bytes());
    k
}

#[must_use]
pub fn pack_label_val(tgen: i64, flag: u32) -> [u8; 13] {
    let mut v = [0u8; 13];
    v[0] = KSNAP;
    v[1..9].copy_from_slice(&tgen.to_be_bytes());
    v[9..13].copy_from_slice(&flag.to_be_bytes());
    v
}

pub fn unpack_label_val(v: &[u8]) -> Result<(i64, u32), GefsError> {
    if v.len() != 13 || v[0] != KSNAP {
        return Err(GefsError::Corrupt(String::from("bad Klabel value")));
    }
    let tgen = i64::from_be_bytes(v[1..9].try_into().expect("8"));
    let flag = u32::from_be_bytes(v[9..13].try_into().expect("4"));
    Ok((tgen, flag))
}

#[must_use]
pub fn pack_snap_key(tgen: i64) -> [u8; 9] {
    let mut k = [0u8; 9];
    k[0] = KSNAP;
    k[1..9].copy_from_slice(&tgen.to_be_bytes());
    k
}

#[must_use]
pub fn pack_dlist_key(dgen: i64, bgen: i64) -> [u8; 17] {
    let mut k = [0u8; 17];
    k[0] = KDLIST;
    k[1..9].copy_from_slice(&dgen.to_be_bytes());
    k[9..17].copy_from_slice(&bgen.to_be_bytes());
    k
}

#[must_use]
pub fn pack_dlist_val(hd: Bptr, tl: Bptr) -> [u8; 48] {
    let mut v = [0u8; 48];
    v[0..24].copy_from_slice(&hd.pack());
    v[24..48].copy_from_slice(&tl.pack());
    v
}

pub fn unpack_dlist_val(v: &[u8]) -> Result<(Bptr, Bptr), GefsError> {
    if v.len() != 48 {
        return Err(GefsError::Corrupt(String::from("bad Kdlist value")));
    }
    Ok((Bptr::unpack(&v[0..24])?, Bptr::unpack(&v[24..48])?))
}

// ---------- Leaf & Pivot block serialization matching 9front tree.c ----------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kvp {
    pub k: Vec<u8>,
    pub v: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Msg {
    pub op: u8,
    pub k: Vec<u8>,
    pub v: Vec<u8>,
}

/// Decoded B-epsilon leaf node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeafNode {
    pub kvs: Vec<Kvp>,
}

impl LeafNode {
    #[must_use]
    pub fn fill(&self) -> usize {
        self.kvs.iter().map(|kv| 2 + 2 + kv.k.len() + 2 + kv.v.len()).sum()
    }

    pub fn pack(&self) -> Result<[u8; BLKSZ], GefsError> {
        let mut blk = [0u8; BLKSZ];
        blk[0..2].copy_from_slice(&TLEAF.to_be_bytes());
        let data = &mut blk[LEAFHDSZ..];
        let mut valsz = 0usize;
        for (i, kv) in self.kvs.iter().enumerate() {
            valsz += 2 + kv.k.len() + 2 + kv.v.len();
            if 2 * (i + 1) + valsz > LEAFSPC {
                return Err(GefsError::Corrupt(String::from("leaf overflow")));
            }
            let off = LEAFSPC - valsz;
            #[allow(clippy::cast_possible_truncation)]
            {
                data[2 * i..2 * i + 2].copy_from_slice(&(off as u16).to_be_bytes());
                data[off..off + 2].copy_from_slice(&(kv.k.len() as u16).to_be_bytes());
                data[off + 2..off + 2 + kv.k.len()].copy_from_slice(&kv.k);
                let vo = off + 2 + kv.k.len();
                data[vo..vo + 2].copy_from_slice(&(kv.v.len() as u16).to_be_bytes());
                data[vo + 2..vo + 2 + kv.v.len()].copy_from_slice(&kv.v);
            }
        }
        #[allow(clippy::cast_possible_truncation)]
        {
            blk[2..4].copy_from_slice(&(self.kvs.len() as u16).to_be_bytes());
            blk[4..6].copy_from_slice(&(valsz as u16).to_be_bytes());
        }
        Ok(blk)
    }

    pub fn unpack(blk: &[u8; BLKSZ]) -> Result<Self, GefsError> {
        let ty = u16::from_be_bytes([blk[0], blk[1]]);
        if ty != TLEAF {
            return Err(GefsError::Corrupt(format!("expected Tleaf, got {ty}")));
        }
        let nval = u16::from_be_bytes([blk[2], blk[3]]) as usize;
        let data = &blk[LEAFHDSZ..];
        let mut kvs = Vec::with_capacity(nval);
        for i in 0..nval {
            if 2 * (i + 1) > LEAFSPC {
                return Err(GefsError::Corrupt(String::from("leaf nval out of bounds")));
            }
            let off = u16::from_be_bytes([data[2 * i], data[2 * i + 1]]) as usize;
            if off + 4 > LEAFSPC {
                return Err(GefsError::Corrupt(String::from("leaf kv offset out of bounds")));
            }
            let nk = u16::from_be_bytes([data[off], data[off + 1]]) as usize;
            let kstart = off + 2;
            let kend = kstart + nk;
            if kend + 2 > LEAFSPC {
                return Err(GefsError::Corrupt(String::from("leaf key out of bounds")));
            }
            let nv = u16::from_be_bytes([data[kend], data[kend + 1]]) as usize;
            let vstart = kend + 2;
            let vend = vstart + nv;
            if vend > LEAFSPC {
                return Err(GefsError::Corrupt(String::from("leaf val out of bounds")));
            }
            kvs.push(Kvp {
                k: data[kstart..kend].to_vec(),
                v: data[vstart..vend].to_vec(),
            });
        }
        Ok(Self { kvs })
    }
}

/// One child entry inside a B-epsilon pivot node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PivotEntry {
    pub k: Vec<u8>,
    pub bp: Bptr,
    pub fill: u16,
}

/// Decoded B-epsilon pivot node (pivots + buffered messages).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PivotNode {
    pub pivots: Vec<PivotEntry>,
    pub msgs: Vec<Msg>,
}

impl PivotNode {
    #[must_use]
    pub fn piv_bytes(&self) -> usize {
        self.pivots.iter().map(|p| 2 + 2 + p.k.len() + 2 + PPTRSZ).sum()
    }

    #[must_use]
    pub fn buf_bytes(&self) -> usize {
        self.msgs.iter().map(|m| 2 + 1 + 2 + m.k.len() + 2 + m.v.len()).sum()
    }

    #[must_use]
    pub fn fill(&self) -> usize {
        self.piv_bytes() + self.buf_bytes()
    }

    pub fn pack(&self) -> Result<[u8; BLKSZ], GefsError> {
        let mut blk = [0u8; BLKSZ];
        blk[0..2].copy_from_slice(&TPIVOT.to_be_bytes());
        let data = &mut blk[PIVHDSZ..];

        let mut valsz = 0usize;
        for (i, piv) in self.pivots.iter().enumerate() {
            valsz += 2 + piv.k.len() + 2 + PPTRSZ;
            if 2 * (i + 1) + valsz > PIVSPC {
                return Err(GefsError::Corrupt(String::from("pivot table overflow")));
            }
            let off = PIVSPC - valsz;
            #[allow(clippy::cast_possible_truncation)]
            {
                data[2 * i..2 * i + 2].copy_from_slice(&(off as u16).to_be_bytes());
                data[off..off + 2].copy_from_slice(&(piv.k.len() as u16).to_be_bytes());
                data[off + 2..off + 2 + piv.k.len()].copy_from_slice(&piv.k);
                let vo = off + 2 + piv.k.len();
                data[vo..vo + 2].copy_from_slice(&(PPTRSZ as u16).to_be_bytes());
                data[vo + 2..vo + 2 + PTRSZ].copy_from_slice(&piv.bp.pack());
                data[vo + 2 + PTRSZ..vo + 2 + PPTRSZ].copy_from_slice(&piv.fill.to_be_bytes());
            }
        }

        let buf = &mut data[PIVSPC..PIVSPC + BUFSPC];
        let mut bufsz = 0usize;
        for (i, m) in self.msgs.iter().enumerate() {
            bufsz += 1 + 2 + m.k.len() + 2 + m.v.len();
            if 2 * (i + 1) + bufsz > BUFSPC {
                return Err(GefsError::Corrupt(String::from("pivot msg buffer overflow")));
            }
            let off = BUFSPC - bufsz;
            #[allow(clippy::cast_possible_truncation)]
            {
                buf[2 * i..2 * i + 2].copy_from_slice(&(off as u16).to_be_bytes());
                buf[off] = m.op;
                buf[off + 1..off + 3].copy_from_slice(&(m.k.len() as u16).to_be_bytes());
                buf[off + 3..off + 3 + m.k.len()].copy_from_slice(&m.k);
                let vo = off + 3 + m.k.len();
                buf[vo..vo + 2].copy_from_slice(&(m.v.len() as u16).to_be_bytes());
                buf[vo + 2..vo + 2 + m.v.len()].copy_from_slice(&m.v);
            }
        }

        #[allow(clippy::cast_possible_truncation)]
        {
            blk[2..4].copy_from_slice(&(self.pivots.len() as u16).to_be_bytes());
            blk[4..6].copy_from_slice(&(valsz as u16).to_be_bytes());
            blk[6..8].copy_from_slice(&(self.msgs.len() as u16).to_be_bytes());
            blk[8..10].copy_from_slice(&(bufsz as u16).to_be_bytes());
        }
        Ok(blk)
    }

    pub fn unpack(blk: &[u8; BLKSZ]) -> Result<Self, GefsError> {
        let ty = u16::from_be_bytes([blk[0], blk[1]]);
        if ty != TPIVOT {
            return Err(GefsError::Corrupt(format!("expected Tpivot, got {ty}")));
        }
        let nval = u16::from_be_bytes([blk[2], blk[3]]) as usize;
        let nbuf = u16::from_be_bytes([blk[6], blk[7]]) as usize;
        let data = &blk[PIVHDSZ..];

        let mut pivots = Vec::with_capacity(nval);
        for i in 0..nval {
            if 2 * (i + 1) > PIVSPC {
                return Err(GefsError::Corrupt(String::from("pivot nval out of bounds")));
            }
            let off = u16::from_be_bytes([data[2 * i], data[2 * i + 1]]) as usize;
            if off + 4 > PIVSPC {
                return Err(GefsError::Corrupt(String::from("pivot offset out of bounds")));
            }
            let nk = u16::from_be_bytes([data[off], data[off + 1]]) as usize;
            let kstart = off + 2;
            let kend = kstart + nk;
            if kend + 2 + PPTRSZ > PIVSPC {
                return Err(GefsError::Corrupt(String::from("pivot key/ptr out of bounds")));
            }
            let nv = u16::from_be_bytes([data[kend], data[kend + 1]]) as usize;
            if nv != PPTRSZ {
                return Err(GefsError::Corrupt(format!("pivot ptr len {nv} != {PPTRSZ}")));
            }
            let vstart = kend + 2;
            let bp = Bptr::unpack(&data[vstart..vstart + PTRSZ])?;
            let fill = u16::from_be_bytes([data[vstart + PTRSZ], data[vstart + PTRSZ + 1]]);
            pivots.push(PivotEntry {
                k: data[kstart..kend].to_vec(),
                bp,
                fill,
            });
        }

        let buf = &data[PIVSPC..PIVSPC + BUFSPC];
        let mut msgs = Vec::with_capacity(nbuf);
        for i in 0..nbuf {
            if 2 * (i + 1) > BUFSPC {
                return Err(GefsError::Corrupt(String::from("pivot nbuf out of bounds")));
            }
            let off = u16::from_be_bytes([buf[2 * i], buf[2 * i + 1]]) as usize;
            if off + 5 > BUFSPC {
                return Err(GefsError::Corrupt(String::from("pivot msg offset out of bounds")));
            }
            let op = buf[off];
            let nk = u16::from_be_bytes([buf[off + 1], buf[off + 2]]) as usize;
            let kstart = off + 3;
            let kend = kstart + nk;
            if kend + 2 > BUFSPC {
                return Err(GefsError::Corrupt(String::from("pivot msg key out of bounds")));
            }
            let nv = u16::from_be_bytes([buf[kend], buf[kend + 1]]) as usize;
            let vstart = kend + 2;
            let vend = vstart + nv;
            if vend > BUFSPC {
                return Err(GefsError::Corrupt(String::from("pivot msg val out of bounds")));
            }
            msgs.push(Msg {
                op,
                k: buf[kstart..kend].to_vec(),
                v: buf[vstart..vend].to_vec(),
            });
        }
        Ok(Self { pivots, msgs })
    }
}

/// Decoded allocation log or deadlist block (`Tlog` / `Tdlist`).
#[derive(Debug, Clone)]
pub struct LogBlock {
    pub ty: u16,
    pub logp: Bptr,
    pub payload: Vec<u8>,
}

impl LogBlock {
    pub fn pack(&self) -> Result<[u8; BLKSZ], GefsError> {
        if self.payload.len() > LOGSPC {
            return Err(GefsError::Corrupt(String::from("log block overflow")));
        }
        let mut blk = [0u8; BLKSZ];
        blk[0..2].copy_from_slice(&self.ty.to_be_bytes());
        #[allow(clippy::cast_possible_truncation)]
        blk[2..4].copy_from_slice(&(self.payload.len() as u16).to_be_bytes());
        let h = bufhash(&self.payload);
        blk[4..12].copy_from_slice(&h.to_be_bytes());
        blk[12..36].copy_from_slice(&self.logp.pack());
        blk[LOGHDSZ..LOGHDSZ + self.payload.len()].copy_from_slice(&self.payload);
        Ok(blk)
    }

    pub fn unpack(blk: &[u8; BLKSZ], expect_ty: u16) -> Result<Self, GefsError> {
        let ty = u16::from_be_bytes([blk[0], blk[1]]);
        if ty != expect_ty {
            return Err(GefsError::Corrupt(format!("expected log type {expect_ty}, got {ty}")));
        }
        let logsz = u16::from_be_bytes([blk[2], blk[3]]) as usize;
        if logsz > LOGSPC {
            return Err(GefsError::Corrupt(String::from("logsz out of bounds")));
        }
        let stored_hash = u64::from_be_bytes(blk[4..12].try_into().expect("8"));
        let logp = Bptr::unpack(&blk[12..36])?;
        let payload = blk[LOGHDSZ..LOGHDSZ + logsz].to_vec();
        let ck = bufhash(&payload);
        if ck != stored_hash {
            return Err(GefsError::Corrupt(format!(
                "log block hash mismatch {ck:#x} != {stored_hash:#x}"
            )));
        }
        Ok(Self { ty, logp, payload })
    }
}

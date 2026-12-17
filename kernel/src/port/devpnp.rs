//! `#$`, the device tree as files ([DRIVER-MODEL.md §6]).
//!
//! ```text
//! #$/
//!     ctl         "freeze", "thaw", "rescan"
//!     events      tree changes, one line each
//!     waiting     nodes still Waiting
//!     graph       dependency graph, one edge per line
//!     N/
//!         name status ident res deps ctl parent
//!         children/
//!             <child-id>
//! ```

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use abi::{DMDIR, OpenMode, QTDIR, QTFILE, Qid};
use devtree::DeviceId;

use crate::port::chan::{self, Chan, Walkqid};
use crate::port::dev::{self, Dev, Entry};
use crate::port::devmgr;
use crate::port::error::{EBADCTL, EBADSPEC, ENONEXIST, EPERM, Result};

pub(crate) struct Pnp;
pub(crate) static PNP: Pnp = Pnp;

// Qid encoding:
//   high 32 bits: node DeviceId (0 for root files)
//   low  8 bits:  file kind
const Q_ROOT: u64 = 0;
const Q_CTL: u64 = 1;
const Q_EVENTS: u64 = 2;
const Q_WAITING: u64 = 3;
const Q_GRAPH: u64 = 4;
const Q_NODE_DIR: u64 = 10;
const Q_NODE_NAME: u64 = 11;
const Q_NODE_STATUS: u64 = 12;
const Q_NODE_IDENT: u64 = 13;
const Q_NODE_RES: u64 = 14;
const Q_NODE_DEPS: u64 = 15;
const Q_NODE_CTL: u64 = 16;
const Q_NODE_PARENT: u64 = 17;
const Q_NODE_CHILDREN: u64 = 18;
const Q_NODE_CHILD_ENTRY: u64 = 19;

const fn mk_qid(id: u32, kind: u64, dir: bool) -> Qid {
    Qid {
        path: ((id as u64) << 16) | kind,
        vers: 0,
        ty: if dir { QTDIR } else { QTFILE },
    }
}

const fn qid_kind(q: Qid) -> u64 {
    q.path & 0xffff
}

#[allow(clippy::cast_possible_truncation)]
const fn qid_node(q: Qid) -> DeviceId {
    DeviceId((q.path >> 16) as u32)
}

const ROOT_QID: Qid = mk_qid(0, Q_ROOT, true);

const ROOT_FILES: &[(&str, u64, u32)] = &[
    ("ctl", Q_CTL, 0o664),
    ("events", Q_EVENTS, 0o444),
    ("waiting", Q_WAITING, 0o444),
    ("graph", Q_GRAPH, 0o444),
];

const NODE_FILES: &[(&str, u64, u32, bool)] = &[
    ("name", Q_NODE_NAME, 0o444, false),
    ("status", Q_NODE_STATUS, 0o444, false),
    ("ident", Q_NODE_IDENT, 0o444, false),
    ("res", Q_NODE_RES, 0o444, false),
    ("deps", Q_NODE_DEPS, 0o444, false),
    ("ctl", Q_NODE_CTL, 0o664, false),
    ("parent", Q_NODE_PARENT, 0o444, false),
    ("children", Q_NODE_CHILDREN, DMDIR | 0o555, true),
];

fn dirgen(c: &Chan, i: usize) -> Option<Entry> {
    match qid_kind(c.qid) {
        Q_ROOT => {
            if let Some(&(name, kind, perm)) = ROOT_FILES.get(i) {
                return Some(Entry::new(name, mk_qid(0, kind, false), 0, perm));
            }
            let ids = devmgr::node_ids();
            let id = *ids.get(i - ROOT_FILES.len())?;
            Some(Entry::new(
                &format!("{}", id.0),
                mk_qid(id.0, Q_NODE_DIR, true),
                0,
                DMDIR | 0o555,
            ))
        }
        Q_NODE_DIR => {
            let id = qid_node(c.qid);
            let &(name, kind, perm, is_dir) = NODE_FILES.get(i)?;
            Some(Entry::new(name, mk_qid(id.0, kind, is_dir), 0, perm))
        }
        Q_NODE_CHILDREN => {
            let id = qid_node(c.qid);
            let kids = devmgr::node_children(id);
            let child = *kids.get(i)?;
            Some(Entry::new(
                &format!("{}", child.0),
                mk_qid(child.0, Q_NODE_CHILD_ENTRY, false),
                0,
                0o444,
            ))
        }
        _ => None,
    }
}

fn parent_of(c: &Chan) -> Qid {
    match qid_kind(c.qid) {
        Q_NODE_CHILDREN | Q_NODE_CHILD_ENTRY => mk_qid(qid_node(c.qid).0, Q_NODE_DIR, true),
        _ => ROOT_QID,
    }
}

fn entry_for(c: &Chan) -> Result<Entry> {
    let id = qid_node(c.qid);
    let e = match qid_kind(c.qid) {
        Q_ROOT => Entry::new(chan::last_elem(c.name()), ROOT_QID, 0, DMDIR | 0o555),
        Q_CTL | Q_NODE_CTL => Entry::new("ctl", c.qid, 0, 0o664),
        Q_EVENTS => Entry::new("events", c.qid, 0, 0o444),
        Q_WAITING => Entry::new("waiting", c.qid, 0, 0o444),
        Q_GRAPH => Entry::new("graph", c.qid, 0, 0o444),
        Q_NODE_DIR => {
            if !devmgr::node_exists(id) {
                return Err(ENONEXIST.into());
            }
            Entry::new(&format!("{}", id.0), c.qid, 0, DMDIR | 0o555)
        }
        Q_NODE_NAME => Entry::new("name", c.qid, 0, 0o444),
        Q_NODE_STATUS => Entry::new("status", c.qid, 0, 0o444),
        Q_NODE_IDENT => Entry::new("ident", c.qid, 0, 0o444),
        Q_NODE_RES => Entry::new("res", c.qid, 0, 0o444),
        Q_NODE_DEPS => Entry::new("deps", c.qid, 0, 0o444),
        Q_NODE_PARENT => Entry::new("parent", c.qid, 0, 0o444),
        Q_NODE_CHILDREN => Entry::new("children", c.qid, 0, DMDIR | 0o555),
        Q_NODE_CHILD_ENTRY => Entry::new(&format!("{}", id.0), c.qid, 0, 0o444),
        _ => return Err(ENONEXIST.into()),
    };
    Ok(e)
}

impl Dev for Pnp {
    fn dc(&self) -> char {
        '$'
    }

    fn name(&self) -> &'static str {
        "pnp"
    }

    fn attach(&self, spec: &str) -> Result<Chan> {
        if !spec.is_empty() {
            return Err(EBADSPEC.into());
        }
        Ok(Chan::new(&PNP, 0, ROOT_QID, String::from("#$")))
    }

    fn walk(&self, c: &Chan, names: &[&str]) -> Result<Walkqid> {
        dev::walk_gen(c, names, &dirgen, &parent_of)
    }

    fn stat(&self, c: &Chan) -> Result<Vec<u8>> {
        Ok(entry_for(c)?.encode_chan(c))
    }

    fn open(&self, c: Chan, mode: OpenMode) -> Result<Arc<Chan>> {
        let perm = entry_for(&c)?.perm;
        dev::open_checked(c, mode, perm)
    }

    fn read(&self, c: &Chan, buf: &mut [u8], offset: u64) -> Result<usize> {
        if c.qid.is_dir() {
            return dev::dirread_gen(c, buf, offset, &dirgen);
        }
        let id = qid_node(c.qid);
        let text = match qid_kind(c.qid) {
            Q_CTL | Q_NODE_CTL => String::new(),
            Q_EVENTS => devmgr::format_events(),
            Q_WAITING => devmgr::format_waiting(),
            Q_GRAPH => devmgr::format_graph(),
            Q_NODE_NAME => devmgr::format_node_file(id, "name")?,
            Q_NODE_STATUS => devmgr::format_node_file(id, "status")?,
            Q_NODE_IDENT => devmgr::format_node_file(id, "ident")?,
            Q_NODE_RES => devmgr::format_node_file(id, "res")?,
            Q_NODE_DEPS => devmgr::format_node_file(id, "deps")?,
            Q_NODE_PARENT => devmgr::format_node_file(id, "parent")?,
            Q_NODE_CHILD_ENTRY => format!("{}\n", id.0),
            _ => return Err(ENONEXIST.into()),
        };
        Ok(dev::read_bytes(text.as_bytes(), buf, offset))
    }

    fn write(&self, c: &Chan, buf: &[u8], _offset: u64) -> Result<usize> {
        let cmd = core::str::from_utf8(buf).map_err(|_| EBADCTL)?;
        match qid_kind(c.qid) {
            Q_CTL => {
                devmgr::write_global_ctl(cmd)?;
                Ok(buf.len())
            }
            Q_NODE_CTL => {
                devmgr::write_node_ctl(qid_node(c.qid), cmd)?;
                Ok(buf.len())
            }
            _ => Err(EPERM.into()),
        }
    }
}

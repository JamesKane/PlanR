//! `#i`, the Plan R draw device (`draw(3)` + ADR 0013):
//!
//! ```text
//! #i/
//!   screen              read-only Plan 9 image(6) snapshot of screen 0
//!   draw/
//!     new               open to allocate client slot <n> (becomes <n>/ctl)
//!     dpi               read/write "<dpi> <scale_num> <scale_den>\n"
//!     <n>/
//!       ctl             12-field client/image header; write 4-byte image id
//!       data            binary #i command stream (A..Y); read pixel reply (`r`)
//!       colormap        256-entry RGB colormap compatibility file
//!       refresh         RefMesg uncover notification stream
//! ```

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use abi::{DMDIR, OpenMode, QTDIR, QTFILE, Qid};
use memdraw::{DpiInfo, DrawServer, Rectangle};

use crate::port::chan::{self, Chan, Walkqid};
use crate::port::dev::{self, Dev, Entry};
use crate::port::display;
use crate::port::error::{EBADARG, EBADSPEC, ENONEXIST, EPERM, Result};
use crate::port::proc;
use crate::port::qlock::QLock;

// Qid path layout: `(client_id << 8) | kind`.
const QTOP: u64 = 0;
const QSCREEN: u64 = 1;
const QDRAWDIR: u64 = 2;
const QNEW: u64 = 3;
const QDPI: u64 = 4;
const QCLIENTDIR: u64 = 5;
const QCTL: u64 = 6;
const QDATA: u64 = 7;
const QCOLORMAP: u64 = 8;
const QREFRESH: u64 = 9;

fn make_qid(client_id: u32, kind: u64) -> Qid {
    let ty = if matches!(kind, QTOP | QDRAWDIR | QCLIENTDIR) {
        QTDIR
    } else {
        QTFILE
    };
    Qid {
        path: (u64::from(client_id) << 8) | (kind & 0xff),
        vers: 0,
        ty,
    }
}

fn qid_kind(path: u64) -> u64 {
    path & 0xff
}

fn qid_client(path: u64) -> u32 {
    #[allow(clippy::cast_possible_truncation)]
    ((path >> 8) as u32)
}

struct DrawState {
    server: Option<DrawServer>,
    /// Open `ctl` reference count per client slot; slot is freed when it drops to 0.
    ctl_refs: BTreeMap<u32, usize>,
}

impl DrawState {
    fn ensure_server(&mut self) -> &mut DrawServer {
        if self.server.is_none() {
            let (w, h, dpi) = display::active_mode().map_or((1024, 768, DpiInfo::default()), |m| {
                (m.width.cast_signed(), m.height.cast_signed(), m.dpi)
            });
            self.server = Some(DrawServer::new(w, h, dpi));
        }
        self.server.as_mut().expect("server initialized")
    }
}

static STATE: QLock<DrawState> = QLock::new(DrawState {
    server: None,
    ctl_refs: BTreeMap::new(),
});

pub(crate) struct DrawDev;

pub(crate) static DRAW: DrawDev = DrawDev;

fn flush_hardware(srv: &DrawServer, dirty: Rectangle) {
    if dirty.is_empty() {
        return;
    }
    if let Some(backend) = display::active() {
        backend.blit_rect(&srv.screen, dirty);
        backend.flush_rect(dirty);
    }
}

fn perm_for(kind: u64) -> u32 {
    match kind {
        QTOP | QDRAWDIR | QCLIENTDIR => DMDIR | 0o555,
        QSCREEN | QREFRESH => 0o444,
        QNEW => 0o666,
        QDPI | QCTL | QDATA | QCOLORMAP => 0o660,
        _ => 0,
    }
}

fn dirgen_top(_: &Chan, i: usize) -> Option<Entry> {
    match i {
        0 => Some(Entry::new("draw", make_qid(0, QDRAWDIR), 0, perm_for(QDRAWDIR))),
        1 => Some(Entry::new("screen", make_qid(0, QSCREEN), 0, perm_for(QSCREEN))),
        _ => None,
    }
}

fn dirgen_client(c: &Chan, i: usize) -> Option<Entry> {
    let cid = qid_client(c.qid.path);
    match i {
        0 => Some(Entry::new("colormap", make_qid(cid, QCOLORMAP), 0, perm_for(QCOLORMAP))),
        1 => Some(Entry::new("ctl", make_qid(cid, QCTL), 144, perm_for(QCTL))),
        2 => Some(Entry::new("data", make_qid(cid, QDATA), 0, perm_for(QDATA))),
        3 => Some(Entry::new("refresh", make_qid(cid, QREFRESH), 0, perm_for(QREFRESH))),
        _ => None,
    }
}

fn parent_qid(path: u64) -> Qid {
    match qid_kind(path) {
        QTOP | QDRAWDIR | QSCREEN => make_qid(0, QTOP),
        QNEW | QDPI | QCLIENTDIR => make_qid(0, QDRAWDIR),
        _ => make_qid(qid_client(path), QCLIENTDIR),
    }
}

impl Dev for DrawDev {
    fn dc(&self) -> char {
        'i'
    }

    fn name(&self) -> &'static str {
        "draw"
    }

    fn attach(&self, spec: &str) -> Result<Chan> {
        if !spec.is_empty() {
            return Err(EBADSPEC.into());
        }
        Ok(Chan::new(&DRAW, 0, make_qid(0, QTOP), String::from("#i")))
    }

    fn walk(&self, c: &Chan, names: &[&str]) -> Result<Walkqid> {
        dev::devwalk(c, names, |dir, name| {
            if name == ".." {
                return Ok(Some(dir.child(parent_qid(dir.qid.path), "..")));
            }
            match qid_kind(dir.qid.path) {
                QTOP => match name {
                    "draw" => Ok(Some(dir.child(make_qid(0, QDRAWDIR), name))),
                    "screen" => Ok(Some(dir.child(make_qid(0, QSCREEN), name))),
                    _ => Ok(None),
                },
                QDRAWDIR => match name {
                    "new" => Ok(Some(dir.child(make_qid(0, QNEW), name))),
                    "dpi" => Ok(Some(dir.child(make_qid(0, QDPI), name))),
                    other => {
                        let Ok(cid) = other.parse::<u32>() else {
                            return Ok(None);
                        };
                        let s = proc::sleepable().ok_or(EPERM)?;
                        let st = STATE.lock(&s);
                        let exists = st.server.as_ref().is_some_and(|srv| srv.has_client(cid));
                        Ok(exists.then(|| dir.child(make_qid(cid, QCLIENTDIR), name)))
                    }
                },
                QCLIENTDIR => {
                    let cid = qid_client(dir.qid.path);
                    let next = match name {
                        "ctl" => make_qid(cid, QCTL),
                        "data" => make_qid(cid, QDATA),
                        "colormap" => make_qid(cid, QCOLORMAP),
                        "refresh" => make_qid(cid, QREFRESH),
                        _ => return Ok(None),
                    };
                    Ok(Some(dir.child(next, name)))
                }
                _ => Ok(None),
            }
        })
    }

    fn stat(&self, c: &Chan) -> Result<Vec<u8>> {
        let kind = qid_kind(c.qid.path);
        let name = chan::last_elem(c.name());
        let len = if kind == QCTL { 144 } else { 0 };
        let e = Entry::new(name, c.qid, len, perm_for(kind));
        Ok(e.encode_chan(c))
    }

    fn open(&self, mut c: Chan, mode: OpenMode) -> Result<Arc<Chan>> {
        let kind = qid_kind(c.qid.path);
        dev::check_open(&c, mode, perm_for(kind))?;
        let s = proc::sleepable().ok_or(EPERM)?;
        if kind == QNEW {
            display::enter_graphics_mode();
            let mut st = STATE.lock(&s);
            let srv = st.ensure_server();
            let (cid, _) = srv.new_client();
            st.ctl_refs.insert(cid, 1);
            c.qid = make_qid(cid, QCTL);
        } else if kind == QCTL {
            let cid = qid_client(c.qid.path);
            let mut st = STATE.lock(&s);
            let Some(refs) = st.ctl_refs.get_mut(&cid) else {
                return Err(ENONEXIST.into());
            };
            *refs += 1;
        }
        Ok(c.opened(mode))
    }

    fn close(&self, c: &Chan) {
        if qid_kind(c.qid.path) != QCTL {
            return;
        }
        let Some(s) = proc::sleepable() else {
            return;
        };
        let cid = qid_client(c.qid.path);
        let mut st = STATE.lock(&s);
        let drop_client = if let Some(refs) = st.ctl_refs.get_mut(&cid) {
            *refs = refs.saturating_sub(1);
            *refs == 0
        } else {
            false
        };
        if drop_client {
            st.ctl_refs.remove(&cid);
            if let Some(ref mut srv) = st.server
                && let Some(dirty) = srv.close_client(cid)
            {
                flush_hardware(srv, dirty);
            }
            if st.ctl_refs.is_empty() {
                display::leave_graphics_mode();
            }
        }
    }

    fn read(&self, c: &Chan, buf: &mut [u8], offset: u64) -> Result<usize> {
        let s = proc::sleepable().ok_or(EPERM)?;
        let kind = qid_kind(c.qid.path);
        match kind {
            QTOP => dev::dirread_gen(c, buf, offset, &dirgen_top),
            QDRAWDIR => {
                let cids = {
                    let st = STATE.lock(&s);
                    st.server.as_ref().map_or_else(Vec::new, DrawServer::client_ids)
                };
                let mut entries = Vec::with_capacity(2 + cids.len());
                entries.push(Entry::new("dpi", make_qid(0, QDPI), 0, perm_for(QDPI)));
                entries.push(Entry::new("new", make_qid(0, QNEW), 0, perm_for(QNEW)));
                for cid in cids {
                    entries.push(Entry::new(
                        &format!("{cid}"),
                        make_qid(cid, QCLIENTDIR),
                        0,
                        perm_for(QCLIENTDIR),
                    ));
                }
                let list = |_c: &Chan, i: usize| entries.get(i).cloned();
                dev::dirread_gen(c, buf, offset, &list)
            }
            QCLIENTDIR => dev::dirread_gen(c, buf, offset, &dirgen_client),
            QSCREEN => {
                let bytes = {
                    let mut st = STATE.lock(&s);
                    let srv = st.ensure_server();
                    srv.screen.to_plan9_image_file()
                };
                Ok(dev::read_bytes(&bytes, buf, offset))
            }
            QDPI => {
                let text = {
                    let mut st = STATE.lock(&s);
                    let srv = st.ensure_server();
                    srv.dpi.format()
                };
                Ok(dev::read_bytes(text.as_bytes(), buf, offset))
            }
            QCTL => {
                let cid = qid_client(c.qid.path);
                let text = {
                    let st = STATE.lock(&s);
                    let srv = st.server.as_ref().ok_or(ENONEXIST)?;
                    srv.ctl_info(cid).ok_or(ENONEXIST)?.format()
                };
                // Plan 9 ctl reads always return from offset 0 when offset == 0 or
                // support repeated reads after writing a new image id.
                let bytes = text.as_bytes();
                let n = bytes.len().min(buf.len());
                buf[..n].copy_from_slice(&bytes[..n]);
                Ok(n)
            }
            QDATA => {
                let cid = qid_client(c.qid.path);
                let reply = {
                    let mut st = STATE.lock(&s);
                    let srv = st.server.as_mut().ok_or(ENONEXIST)?;
                    srv.take_reply(cid)
                };
                let n = reply.len().min(buf.len());
                buf[..n].copy_from_slice(&reply[..n]);
                Ok(n)
            }
            QCOLORMAP => {
                let mut text = String::new();
                for i in 0..256u32 {
                    let _ = core::fmt::Write::write_fmt(&mut text, format_args!("{i} {i} {i} {i}\n"));
                }
                Ok(dev::read_bytes(text.as_bytes(), buf, offset))
            }
            QREFRESH => {
                let cid = qid_client(c.qid.path);
                let item = {
                    let mut st = STATE.lock(&s);
                    st.server.as_mut().and_then(|srv| srv.pop_refresh(cid))
                };
                if let Some((img_id, r)) = item {
                    let mut out = [0u8; 20];
                    out[0..4].copy_from_slice(&img_id.to_le_bytes());
                    out[4..8].copy_from_slice(&r.min.x.to_le_bytes());
                    out[8..12].copy_from_slice(&r.min.y.to_le_bytes());
                    out[12..16].copy_from_slice(&r.max.x.to_le_bytes());
                    out[16..20].copy_from_slice(&r.max.y.to_le_bytes());
                    let n = out.len().min(buf.len());
                    buf[..n].copy_from_slice(&out[..n]);
                    Ok(n)
                } else {
                    Ok(0)
                }
            }
            _ => Err(EPERM.into()),
        }
    }

    fn write(&self, c: &Chan, buf: &[u8], _offset: u64) -> Result<usize> {
        let s = proc::sleepable().ok_or(EPERM)?;
        let kind = qid_kind(c.qid.path);
        match kind {
            QDPI => {
                let text = core::str::from_utf8(buf).map_err(|_| EBADARG)?;
                let dpi = DpiInfo::parse(text).ok_or(EBADARG)?;
                display::set_dpi(dpi);
                let mut st = STATE.lock(&s);
                let srv = st.ensure_server();
                srv.dpi = dpi;
                Ok(buf.len())
            }
            QCTL => {
                if buf.len() != 4 {
                    return Err(EBADARG.into());
                }
                let img_id = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
                let cid = qid_client(c.qid.path);
                let mut st = STATE.lock(&s);
                let srv = st.server.as_mut().ok_or(ENONEXIST)?;
                srv.set_current_image(cid, img_id).map_err(|_| EBADARG)?;
                Ok(4)
            }
            QDATA => {
                let cid = qid_client(c.qid.path);
                let mut st = STATE.lock(&s);
                let srv = st.server.as_mut().ok_or(ENONEXIST)?;
                let dirty = srv.exec_data(cid, buf).map_err(|_| EBADARG)?;
                if let Some(d) = dirty {
                    flush_hardware(srv, d);
                }
                Ok(buf.len())
            }
            QCOLORMAP => Ok(buf.len()),
            _ => Err(EPERM.into()),
        }
    }
}

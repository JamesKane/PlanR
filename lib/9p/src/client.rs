//! A 9P2000 client: synchronous RPCs over a [`Transport`], for user-space
//! file-system clients and tools (Plan 9's `lib9pclient` / `9pclient(2)`).
//!
//! [`Client`] negotiates the protocol version and message size, assigns
//! tags and fids, encodes requests, checks reply tags and message types,
//! and surfaces `Rerror` text as [`Ename`].

use alloc::borrow::{Cow, ToOwned};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use abi::Dir;

pub use crate::common::{Chatty, Ename, MSIZE_MIN, Result, Stat, Transport};
use crate::common::{read_msg, write_all};
use crate::{Elems, IOHDRSZ, MAXWELEM, NOFID, NOTAG, Qid, Rmsg, Tmsg, VERSION};

/// A 9P2000 client speaking over `T`.
pub struct Client<T: Transport> {
    transport: T,
    msize: u32,
    next_fid: u32,
    next_tag: u16,
    tx: Vec<u8>,
    rx: Vec<u8>,
    chatty: Option<Chatty>,
}

impl<T: Transport> fmt::Debug for Client<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("msize", &self.msize)
            .field("next_fid", &self.next_fid)
            .field("next_tag", &self.next_tag)
            .finish_non_exhaustive()
    }
}

impl<T: Transport> Client<T> {
    /// A new client over `transport` willing to speak messages up to
    /// `max_msize` bytes (clamped up to [`MSIZE_MIN`]). Call [`Self::version`]
    /// before issuing file operations, or use [`Self::mount`].
    #[must_use]
    pub fn new(transport: T, max_msize: u32) -> Client<T> {
        let msize = max_msize.max(MSIZE_MIN);
        let cap = msize as usize;
        Client {
            transport,
            msize,
            next_fid: 1,
            next_tag: 1,
            tx: vec![0u8; cap],
            rx: vec![0u8; cap],
            chatty: None,
        }
    }

    /// Negotiates `9P2000` and attaches to `aname` as `uname` without
    /// authentication, returning `(client, root_fid, root_qid)`.
    pub fn mount(transport: T, max_msize: u32, uname: &str, aname: &str) -> Result<(Client<T>, u32, Qid)> {
        let mut c = Client::new(transport, max_msize);
        c.version()?;
        let (fid, qid) = c.attach(None, uname, aname)?;
        Ok((c, fid, qid))
    }

    /// Passes each request and reply, as text, to `trace`.
    pub fn set_chatty(&mut self, trace: Chatty) {
        self.chatty = Some(trace);
    }

    /// Negotiated maximum message size in bytes.
    #[must_use]
    pub fn msize(&self) -> u32 {
        self.msize
    }

    /// Maximum payload bytes in a single `Tread` or `Twrite`.
    #[must_use]
    pub fn iounit(&self) -> u32 {
        #[allow(clippy::cast_possible_truncation)] // IOHDRSZ is 24
        let hdr = IOHDRSZ as u32;
        self.msize - hdr
    }

    /// Borrows the underlying transport.
    #[must_use]
    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// Mutably borrows the underlying transport.
    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    /// Unwraps the underlying transport.
    #[must_use]
    pub fn into_transport(self) -> T {
        self.transport
    }

    /// Allocates a fresh fid (never [`NOFID`]).
    pub fn alloc_fid(&mut self) -> u32 {
        let fid = self.next_fid;
        self.next_fid = self.next_fid.wrapping_add(1);
        if self.next_fid == NOFID || self.next_fid == 0 {
            self.next_fid = 1;
        }
        fid
    }

    fn alloc_tag(&mut self) -> u16 {
        let tag = self.next_tag;
        self.next_tag = self.next_tag.wrapping_add(1);
        if self.next_tag == NOTAG {
            self.next_tag = 0;
        }
        tag
    }

    fn rpc<F, R>(&mut self, tag: u16, req: &Tmsg<'_>, f: F) -> Result<R>
    where
        F: FnOnce(Rmsg<'_>) -> Result<R>,
    {
        if let Some(trace) = &mut self.chatty {
            trace(format_args!("-> {tag} {req:?}"));
        }
        let n = req.encode(tag, &mut self.tx).map_err(|e| Cow::Borrowed(e.as_str()))?;
        write_all(&mut self.transport, &self.tx[..n])?;
        let Some(got) = read_msg(&mut self.transport, &mut self.rx)? else {
            return Err("9P server closed connection".into());
        };
        let (rtag, reply) = Rmsg::decode(&self.rx[..got]).map_err(|e| Cow::Borrowed(e.as_str()))?;
        if let Some(trace) = &mut self.chatty {
            trace(format_args!("<- {rtag} {reply:?}"));
        }
        if rtag != tag {
            return Err("9P reply tag mismatch".into());
        }
        if let Rmsg::Error { ename } = reply {
            return Err(ename.to_owned().into());
        }
        f(reply)
    }

    /// `Tversion`: negotiates `9P2000` and the session `msize`.
    pub fn version(&mut self) -> Result<u32> {
        let offered = self.msize;
        let req = Tmsg::Version {
            msize: offered,
            version: VERSION,
        };
        let negotiated = self.rpc(NOTAG, &req, |r| match r {
            Rmsg::Version { msize, version } => {
                if version != VERSION {
                    return Err("unsupported 9P version".into());
                }
                if msize < MSIZE_MIN || msize > offered {
                    return Err("bad 9P negotiated msize".into());
                }
                Ok(msize)
            }
            _ => Err("unexpected 9P reply to Tversion".into()),
        })?;
        self.msize = negotiated;
        self.tx.resize(negotiated as usize, 0);
        self.rx.resize(negotiated as usize, 0);
        Ok(negotiated)
    }

    /// `Tauth`: requests an authentication fid for `uname` on `aname`.
    pub fn auth(&mut self, uname: &str, aname: &str) -> Result<(u32, Qid)> {
        let afid = self.alloc_fid();
        let tag = self.alloc_tag();
        let req = Tmsg::Auth { afid, uname, aname };
        let qid = self.rpc(tag, &req, |r| match r {
            Rmsg::Auth { aqid } => Ok(aqid),
            _ => Err("unexpected 9P reply to Tauth".into()),
        })?;
        Ok((afid, qid))
    }

    /// `Tattach`: attaches a fresh root fid for `uname` on `aname`.
    pub fn attach(&mut self, afid: Option<u32>, uname: &str, aname: &str) -> Result<(u32, Qid)> {
        let fid = self.alloc_fid();
        let tag = self.alloc_tag();
        let req = Tmsg::Attach {
            fid,
            afid: afid.unwrap_or(NOFID),
            uname,
            aname,
        };
        let qid = self.rpc(tag, &req, |r| match r {
            Rmsg::Attach { qid } => Ok(qid),
            _ => Err("unexpected 9P reply to Tattach".into()),
        })?;
        Ok((fid, qid))
    }

    /// `Tflush`: aborts an in-flight request identified by `oldtag`.
    pub fn flush(&mut self, oldtag: u16) -> Result<()> {
        let tag = self.alloc_tag();
        let req = Tmsg::Flush { oldtag };
        self.rpc(tag, &req, |r| match r {
            Rmsg::Flush => Ok(()),
            _ => Err("unexpected 9P reply to Tflush".into()),
        })
    }

    /// Raw `Twalk` from `fid` to `newfid` over at most [`MAXWELEM`] names.
    /// Per `walk(5)`, `newfid` is bound on the server only if the returned
    /// qid list has the same length as `wnames`.
    pub fn walk_raw(&mut self, fid: u32, newfid: u32, wnames: &[&str]) -> Result<Vec<Qid>> {
        let wnames = Elems::new(wnames).ok_or(Cow::Borrowed("too many 9P walk elements"))?;
        let tag = self.alloc_tag();
        let req = Tmsg::Walk { fid, newfid, wnames };
        self.rpc(tag, &req, |r| match r {
            Rmsg::Walk { wqids } => Ok(wqids.as_slice().to_vec()),
            _ => Err("unexpected 9P reply to Twalk".into()),
        })
    }

    /// Clones `fid` to a fresh fid (`Twalk` with 0 elements).
    pub fn clone_fid(&mut self, fid: u32) -> Result<u32> {
        let newfid = self.alloc_fid();
        let qids = self.walk_raw(fid, newfid, &[])?;
        if !qids.is_empty() {
            return Err("unexpected qids in clone walk".into());
        }
        Ok(newfid)
    }

    /// Walks `fid` along `wnames` (at most [`MAXWELEM`]) to a fresh fid,
    /// returning an error if any element failed to walk.
    pub fn walk(&mut self, fid: u32, wnames: &[&str]) -> Result<(u32, Vec<Qid>)> {
        let newfid = self.alloc_fid();
        let qids = self.walk_raw(fid, newfid, wnames)?;
        if qids.len() != wnames.len() {
            return Err("file does not exist".into());
        }
        Ok((newfid, qids))
    }

    /// Walks a `/`-separated path (of any depth) from `start_fid` to a fresh
    /// fid, returning `(fid, last_qid)` (or `start_qid` when `path` is empty).
    pub fn walk_path(&mut self, start_fid: u32, path: &str) -> Result<(u32, Option<Qid>)> {
        let elems: Vec<&str> = path.split('/').filter(|s| !s.is_empty() && *s != ".").collect();
        if elems.is_empty() {
            let fid = self.clone_fid(start_fid)?;
            return Ok((fid, None));
        }
        let mut cur = start_fid;
        let mut owned = false;
        let mut last = None;
        for chunk in elems.chunks(MAXWELEM) {
            let res = self.walk(cur, chunk);
            match res {
                Ok((next, qids)) => {
                    if owned {
                        let _ = self.clunk(cur);
                    }
                    cur = next;
                    owned = true;
                    last = qids.last().copied();
                }
                Err(e) => {
                    if owned {
                        let _ = self.clunk(cur);
                    }
                    return Err(e);
                }
            }
        }
        Ok((cur, last))
    }

    /// `Topen`: opens `fid` with `mode` (`OREAD`, `OWRITE`, `ORDWR`, `OEXEC`,
    /// plus `OTRUNC`/`ORCLOSE`).
    pub fn open(&mut self, fid: u32, mode: u8) -> Result<(Qid, u32)> {
        let tag = self.alloc_tag();
        let req = Tmsg::Open { fid, mode };
        self.rpc(tag, &req, |r| match r {
            Rmsg::Open { qid, iounit } => Ok((qid, iounit)),
            _ => Err("unexpected 9P reply to Topen".into()),
        })
    }

    /// `Tcreate`: creates `name` in directory `fid` with permissions `perm`
    /// and opens it with `mode`, moving `fid` to the new file.
    pub fn create(&mut self, fid: u32, name: &str, perm: u32, mode: u8) -> Result<(Qid, u32)> {
        let tag = self.alloc_tag();
        let req = Tmsg::Create { fid, name, perm, mode };
        self.rpc(tag, &req, |r| match r {
            Rmsg::Create { qid, iounit } => Ok((qid, iounit)),
            _ => Err("unexpected 9P reply to Tcreate".into()),
        })
    }

    /// `Tread`: reads up to `buf.len().min(iounit())` bytes from `fid` at
    /// `offset`. Returns 0 at end of file.
    pub fn read(&mut self, fid: u32, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let max = self.iounit() as usize;
        let count = u32::try_from(buf.len().min(max)).unwrap_or(self.iounit());
        let tag = self.alloc_tag();
        let req = Tmsg::Read { fid, offset, count };
        self.rpc(tag, &req, |r| match r {
            Rmsg::Read { data } => {
                if data.len() > buf.len() {
                    return Err("9P server returned too many bytes".into());
                }
                buf[..data.len()].copy_from_slice(data);
                Ok(data.len())
            }
            _ => Err("unexpected 9P reply to Tread".into()),
        })
    }

    /// Reads an open file fid from offset 0 to end of file.
    pub fn read_all(&mut self, fid: u32) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut chunk = vec![0u8; self.iounit() as usize];
        let mut offset = 0u64;
        loop {
            let n = self.read(fid, offset, &mut chunk)?;
            if n == 0 {
                return Ok(out);
            }
            out.extend_from_slice(&chunk[..n]);
            offset += n as u64;
        }
    }

    /// Reads an open directory fid from offset 0 and decodes its entries.
    pub fn readdir(&mut self, fid: u32) -> Result<Vec<Stat>> {
        let raw = self.read_all(fid)?;
        let mut entries = Vec::new();
        let mut rest = raw.as_slice();
        while !rest.is_empty() {
            let (d, n) = Dir::decode(rest).ok_or(Cow::Borrowed("malformed directory entry"))?;
            entries.push(Stat::from_dir(&d));
            rest = &rest[n..];
        }
        Ok(entries)
    }

    /// `Twrite`: writes up to `data.len().min(iounit())` bytes to `fid` at
    /// `offset`.
    pub fn write(&mut self, fid: u32, offset: u64, data: &[u8]) -> Result<usize> {
        let max = self.iounit() as usize;
        let slice = &data[..data.len().min(max)];
        let tag = self.alloc_tag();
        let req = Tmsg::Write {
            fid,
            offset,
            data: slice,
        };
        self.rpc(tag, &req, |r| match r {
            Rmsg::Write { count } => {
                let n = count as usize;
                if n > slice.len() {
                    return Err("9P server reported oversized write".into());
                }
                Ok(n)
            }
            _ => Err("unexpected 9P reply to Twrite".into()),
        })
    }

    /// Writes all of `data` to `fid` starting at `offset`, splitting across
    /// `iounit()`-sized messages.
    pub fn write_all(&mut self, fid: u32, mut offset: u64, mut data: &[u8]) -> Result<usize> {
        let total = data.len();
        while !data.is_empty() {
            let n = self.write(fid, offset, data)?;
            if n == 0 {
                return Err("9P short write".into());
            }
            offset += n as u64;
            data = &data[n..];
        }
        Ok(total)
    }

    /// `Tclunk`: releases `fid`.
    pub fn clunk(&mut self, fid: u32) -> Result<()> {
        let tag = self.alloc_tag();
        let req = Tmsg::Clunk { fid };
        self.rpc(tag, &req, |r| match r {
            Rmsg::Clunk => Ok(()),
            _ => Err("unexpected 9P reply to Tclunk".into()),
        })
    }

    /// `Tremove`: removes the file named by `fid` and releases `fid`.
    pub fn remove(&mut self, fid: u32) -> Result<()> {
        let tag = self.alloc_tag();
        let req = Tmsg::Remove { fid };
        self.rpc(tag, &req, |r| match r {
            Rmsg::Remove => Ok(()),
            _ => Err("unexpected 9P reply to Tremove".into()),
        })
    }

    /// `Tstat`: fetches metadata for `fid`.
    pub fn stat(&mut self, fid: u32) -> Result<Stat> {
        let tag = self.alloc_tag();
        let req = Tmsg::Stat { fid };
        self.rpc(tag, &req, |r| match r {
            Rmsg::Stat { stat } => match Dir::decode(stat) {
                Some((d, n)) if n == stat.len() => Ok(Stat::from_dir(&d)),
                _ => Err("malformed Rstat directory entry".into()),
            },
            _ => Err("unexpected 9P reply to Tstat".into()),
        })
    }

    /// `Twstat`: updates metadata for `fid` using fields not set to
    /// [`Dir::DONT_TOUCH`].
    pub fn wstat(&mut self, fid: u32, dir: &Dir<'_>) -> Result<()> {
        let mut buf = vec![0u8; dir.size()];
        dir.encode(&mut buf)
            .ok_or(Cow::Borrowed("failed to encode Twstat entry"))?;
        let tag = self.alloc_tag();
        let req = Tmsg::Wstat { fid, stat: &buf };
        self.rpc(tag, &req, |r| match r {
            Rmsg::Wstat => Ok(()),
            _ => Err("unexpected 9P reply to Twstat".into()),
        })
    }
}

#[cfg(test)]
mod tests {
    use abi::{DMDIR, Dir};

    use super::*;
    use crate::ram::RamFs;
    use crate::srv::{ENOAUTH, Fs, Srv};
    use crate::{ORCLOSE, ORDWR, OREAD, OTRUNC, OWRITE};

    /// Synchronous in-memory transport directly driving a [`Srv`].
    struct Loopback<F: Fs> {
        srv: Srv<F>,
        req: Vec<u8>,
        rep: Vec<u8>,
        rep_pos: usize,
        out_buf: Vec<u8>,
    }

    impl<F: Fs> Loopback<F> {
        fn new(fs: F, msize: u32) -> Self {
            Self {
                srv: Srv::new(fs, msize),
                req: Vec::new(),
                rep: Vec::new(),
                rep_pos: 0,
                out_buf: vec![0u8; msize.max(MSIZE_MIN) as usize],
            }
        }
    }

    impl<F: Fs> Transport for Loopback<F> {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
            let avail = self.rep.len() - self.rep_pos;
            let n = avail.min(buf.len());
            buf[..n].copy_from_slice(&self.rep[self.rep_pos..self.rep_pos + n]);
            self.rep_pos += n;
            if self.rep_pos == self.rep.len() {
                self.rep.clear();
                self.rep_pos = 0;
            }
            Ok(n)
        }

        fn write(&mut self, buf: &[u8]) -> Result<usize> {
            self.req.extend_from_slice(buf);
            if self.req.len() >= 4 {
                let need = crate::msg_size(&self.req).unwrap_or(usize::MAX);
                if self.req.len() >= need {
                    let msg = self.req.drain(..need).collect::<Vec<_>>();
                    let k = self
                        .srv
                        .handle(&msg, &mut self.out_buf)
                        .map_err(|e| Cow::Borrowed(e.as_str()))?;
                    self.rep.extend_from_slice(&self.out_buf[..k]);
                }
            }
            Ok(buf.len())
        }
    }

    /// Feeds fixed bytes to `serve`, then end of file; collects what it writes.
    struct Script {
        input: Vec<u8>,
        pos: usize,
        out: Vec<u8>,
    }

    impl Transport for Script {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
            let n = (self.input.len() - self.pos).min(buf.len());
            buf[..n].copy_from_slice(&self.input[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }

        fn write(&mut self, buf: &[u8]) -> Result<usize> {
            self.out.extend_from_slice(buf);
            Ok(buf.len())
        }
    }

    #[test]
    fn a_malformed_message_gets_an_rerror_and_the_session_goes_on() {
        let mut input = Vec::new();
        // size 7, an unknown type, tag 0x1234.
        input.extend_from_slice(&[7, 0, 0, 0, 0xfe, 0x34, 0x12]);
        // A valid Tversion: size 19, type 100, tag 5, msize 8192, "9P2000".
        input.extend_from_slice(&[19, 0, 0, 0, 100, 5, 0, 0x00, 0x20, 0, 0, 6, 0]);
        input.extend_from_slice(b"9P2000");
        let mut t = Script {
            input,
            pos: 0,
            out: Vec::new(),
        };
        let mut srv = Srv::new(RamFs::new("glenda", clock), 8192);
        srv.serve(&mut t).expect("a bad message must not end the session");
        // First reply: Rerror (107) with tag 0x1234; then Rversion (101), tag 5.
        assert_eq!(t.out[4], 107);
        assert_eq!(&t.out[5..7], &[0x34, 0x12]);
        let first = u32::from_le_bytes(t.out[0..4].try_into().unwrap()) as usize;
        assert_eq!(t.out[first + 4], 101);
        assert_eq!(&t.out[first + 5..first + 7], &[5, 0]);
    }

    fn clock() -> u32 {
        1_700_000_000
    }

    fn mount_ram(client_msize: u32, server_msize: u32) -> (Client<Loopback<RamFs>>, u32) {
        let lo = Loopback::new(RamFs::new("glenda", clock), server_msize);
        let (c, root, qid) = Client::mount(lo, client_msize, "glenda", "").expect("mount");
        assert!(qid.is_dir());
        (c, root)
    }

    #[test]
    fn version_negotiates_minimum_msize_and_auth_returns_rerror() {
        let (mut c, root) = mount_ram(8192, 512);
        assert_eq!(c.msize(), 512);
        assert_eq!(c.iounit(), 512 - 24);
        assert_eq!(c.auth("glenda", "").unwrap_err().as_ref(), ENOAUTH);
        c.flush(42).expect("flush");
        c.clunk(root).expect("clunk root");
        assert_eq!(c.transport().srv.fids(), 0);
    }

    #[test]
    fn create_write_read_multi_chunk_and_readdir() {
        // Small msize forces multi-message reads and writes.
        let (mut c, root) = mount_ram(300, 300);

        // Create a subdirectory and two files inside it.
        let dir_fid = c.clone_fid(root).expect("clone root");
        let (dqid, _) = c.create(dir_fid, "sub", DMDIR | 0o755, OREAD).expect("mkdir sub");
        assert!(dqid.is_dir());
        c.clunk(dir_fid).expect("clunk sub");

        let (sub_fid, _) = c.walk_path(root, "sub").expect("walk sub");
        c.create(sub_fid, "big", 0o644, ORDWR).expect("create big");
        let payload: Vec<u8> = (0..1200).map(|i| u8::try_from(i % 251).unwrap()).collect();
        assert_eq!(c.write_all(sub_fid, 0, &payload).expect("write_all"), payload.len());
        assert_eq!(c.read_all(sub_fid).expect("read_all"), payload);
        let st = c.stat(sub_fid).expect("stat big");
        assert_eq!(st.name, "big");
        assert_eq!(st.length, payload.len() as u64);
        c.clunk(sub_fid).expect("clunk big");

        // Create a second file and list `sub`.
        let (sub2, _) = c.walk_path(root, "/sub/").expect("walk /sub/");
        c.create(sub2, "note", 0o644, OWRITE).expect("create note");
        c.write_all(sub2, 0, b"hi").expect("write note");
        c.clunk(sub2).expect("clunk note");

        let (list_fid, _) = c.walk_path(root, "sub").expect("walk sub for list");
        c.open(list_fid, OREAD).expect("open sub");
        let entries = c.readdir(list_fid).expect("readdir sub");
        let names: Vec<&str> = entries.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["big", "note"]);
        c.clunk(list_fid).expect("clunk list_fid");

        c.clunk(root).expect("clunk root");
        assert_eq!(c.transport().srv.fids(), 0);
    }

    #[test]
    fn partial_walk_wstat_orclose_and_remove() {
        let (mut c, root) = mount_ram(4096, 4096);

        let d = c.clone_fid(root).expect("clone");
        c.create(d, "a", DMDIR | 0o755, OREAD).expect("mkdir a");
        c.clunk(d).expect("clunk");

        // Partial walk: `a` succeeds, `missing` fails; newfid must NOT be bound.
        let spare = c.alloc_fid();
        let qids = c.walk_raw(root, spare, &["a", "missing"]).expect("partial walk");
        assert_eq!(qids.len(), 1);
        assert!(c.clunk(spare).is_err(), "partial walk must not bind newfid");

        // Create file with ORCLOSE, verify it disappears on clunk.
        let (tmp, _) = c.walk_path(root, "a").expect("walk a");
        c.create(tmp, "ephemeral", 0o600, ORDWR | ORCLOSE)
            .expect("create orclose");
        c.write_all(tmp, 0, b"temp").expect("write");
        c.clunk(tmp).expect("clunk orclose");
        assert!(c.walk_path(root, "a/ephemeral").is_err());

        // Create, rename + truncate via wstat, open with OTRUNC, and remove.
        let (f, _) = c.walk_path(root, "a").expect("walk a");
        c.create(f, "old", 0o644, ORDWR).expect("create old");
        c.write_all(f, 0, b"abcdef").expect("write old");
        let rename = Dir {
            name: "new",
            length: 3,
            ..Dir::DONT_TOUCH
        };
        c.wstat(f, &rename).expect("wstat rename+truncate");
        assert_eq!(c.read_all(f).expect("read truncated"), b"abc");
        c.clunk(f).expect("clunk old->new");

        let (f2, _) = c.walk_path(root, "a/new").expect("walk a/new");
        c.open(f2, ORDWR | OTRUNC).expect("open trunc");
        assert_eq!(c.read_all(f2).expect("read empty"), b"");
        c.remove(f2).expect("remove a/new");
        assert!(c.walk_path(root, "a/new").is_err());

        c.clunk(root).expect("clunk root");
        assert_eq!(c.transport().srv.fids(), 0);
    }

    #[test]
    fn deep_walk_path_exceeds_maxwelem() {
        let (mut c, root) = mount_ram(4096, 4096);
        let mut cur = c.clone_fid(root).expect("clone root");
        let mut path = alloc::string::String::new();
        for i in 0..=MAXWELEM {
            let name = alloc::format!("d{i}");
            c.create(cur, &name, DMDIR | 0o755, OREAD).expect("mkdir");
            c.clunk(cur).expect("clunk");
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(&name);
            cur = c.walk_path(root, &path).expect("walk growing path").0;
        }
        c.create(cur, "leaf", 0o644, ORDWR).expect("create leaf");
        c.write_all(cur, 0, b"deep").expect("write leaf");
        c.clunk(cur).expect("clunk leaf");

        let leaf_path = alloc::format!("{path}/leaf");
        let (lf, qid) = c.walk_path(root, &leaf_path).expect("walk deep leaf");
        assert!(qid.is_some());
        c.open(lf, OREAD).expect("open leaf");
        assert_eq!(c.read_all(lf).expect("read leaf"), b"deep");
        c.clunk(lf).expect("clunk leaf");

        c.clunk(root).expect("clunk root");
        assert_eq!(c.transport().srv.fids(), 0);
    }
}

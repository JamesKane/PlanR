//! `plumber`: Plan 9 inter-process message-routing 9P2000 file server (`plumber(4)`).
//!
//! Posts `/srv/plumb.<user>` and mounts at `/mnt/plumb` exposing:
//! - `send`: write `plumb(6)` messages to evaluate against rules and route
//! - `rules`: read or overwrite the active plumbing rules
//! - `<port>`: blocking read queue for each declared port (`edit`, `web`, `image`, ...)

#![no_std]
#![no_main]
#![allow(clippy::result_large_err)]

extern crate alloc;

use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use abi::{BindFlags, DMDIR, QTDIR, QTFILE, Qid, RforkFlags as F};
use ninep::srv::{Fs, ReadStatus, Result as SrvResult, Srv, Stat, Transport};
use plumb::{FsProbe, PlumbMsg, Route, Rules};
use r::{Access, Fd, OpenFlags, OpenMode};

r::main!(run);

const DEFAULT_RULES: &str = "\
# Default Plan R plumbing rules\n\
addr=([0-9]+|/[a-zA-Z0-9_.\\-]+/)\n\
\n\
type is text\n\
data matches ([a-zA-Z0-9_./+\\-]+):($addr)\n\
arg isfile $1\n\
data set $file\n\
attr add addr=$2\n\
plumb to edit\n\
\n\
type is text\n\
data matches ([a-zA-Z0-9_./+\\-]+)\n\
arg isfile $1\n\
data set $file\n\
plumb to edit\n\
\n\
type is text\n\
data matches ([a-zA-Z0-9_./+\\-]+)\n\
arg isdir $1\n\
data set $dir\n\
plumb to edit\n\
\n\
plumb to edit\n\
plumb to web\n\
plumb to image\n\
";

struct LiveFsProbe;

impl FsProbe for LiveFsProbe {
    fn is_file(&self, path: &str) -> bool {
        let Ok(c) = r::cstr(path.as_bytes()) else {
            return false;
        };
        r::dirstat(&c).is_ok_and(|d| d.as_dir().mode & DMDIR == 0)
    }

    fn is_dir(&self, path: &str) -> bool {
        let Ok(c) = r::cstr(path.as_bytes()) else {
            return false;
        };
        r::dirstat(&c).is_ok_and(|d| d.as_dir().mode & DMDIR != 0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PlumbNode {
    Root,
    Send,
    Rules,
    Port(String),
}

struct PortQueue {
    msgs: VecDeque<Vec<u8>>,
    waiters: VecDeque<(u16, usize)>, // (tag, max_count)
}

impl PortQueue {
    fn new() -> Self {
        Self {
            msgs: VecDeque::new(),
            waiters: VecDeque::new(),
        }
    }
}

struct PlumbFs {
    rules_text: String,
    rules: Rules,
    ports: BTreeMap<String, PortQueue>,
    ready: Vec<(u16, SrvResult<Vec<u8>>)>,
    user: String,
}

impl PlumbFs {
    fn new(rules_text: String, user: String) -> Self {
        let rules = Rules::parse(&rules_text, load_include_file);
        let mut ports = BTreeMap::new();
        for p in &rules.ports {
            ports.insert(p.clone(), PortQueue::new());
        }
        Self {
            rules_text,
            rules,
            ports,
            ready: Vec::new(),
            user,
        }
    }

    fn reload_rules(&mut self, text: String) {
        self.rules = Rules::parse(&text, load_include_file);
        self.rules_text = text;
        for p in &self.rules.ports {
            self.ports.entry(p.clone()).or_insert_with(PortQueue::new);
        }
    }

    fn deliver(&mut self, port: &str, msg: &PlumbMsg) {
        let packed = msg.pack();
        let q = self.ports.entry(String::from(port)).or_insert_with(PortQueue::new);
        if let Some((tag, max_count)) = q.waiters.pop_front() {
            let mut slice = packed;
            slice.truncate(max_count);
            self.ready.push((tag, Ok(slice)));
        } else {
            if q.msgs.len() >= 64 {
                let _ = q.msgs.pop_front();
            }
            q.msgs.push_back(packed);
        }
    }

    fn qid_for(node: &PlumbNode) -> Qid {
        match node {
            PlumbNode::Root => Qid {
                path: 1,
                vers: 0,
                ty: QTDIR,
            },
            PlumbNode::Send => Qid {
                path: 2,
                vers: 0,
                ty: QTFILE,
            },
            PlumbNode::Rules => Qid {
                path: 3,
                vers: 0,
                ty: QTFILE,
            },
            PlumbNode::Port(name) => {
                let mut h = 100u64;
                for &b in name.as_bytes() {
                    h = h.wrapping_mul(31).wrapping_add(u64::from(b));
                }
                Qid {
                    path: h,
                    vers: 0,
                    ty: QTFILE,
                }
            }
        }
    }

    fn stat_for(&self, node: &PlumbNode) -> Stat {
        let (name, mode, length) = match node {
            PlumbNode::Root => (String::from("/"), DMDIR | 0o555, 0),
            PlumbNode::Send => (String::from("send"), 0o222, 0),
            PlumbNode::Rules => (String::from("rules"), 0o644, self.rules_text.len() as u64),
            PlumbNode::Port(p) => (p.clone(), 0o444, 0),
        };
        Stat {
            qid: Self::qid_for(node),
            mode,
            atime: 0,
            mtime: 0,
            length,
            name,
            uid: self.user.clone(),
            gid: self.user.clone(),
            muid: self.user.clone(),
        }
    }
}

impl Fs for PlumbFs {
    type File = PlumbNode;

    fn attach(&mut self, _uname: &str, _aname: &str) -> SrvResult<Self::File> {
        Ok(PlumbNode::Root)
    }

    fn qid(&self, f: &Self::File) -> Qid {
        Self::qid_for(f)
    }

    fn walk(&mut self, dir: &Self::File, name: &str, _uname: &str) -> SrvResult<Self::File> {
        if *dir != PlumbNode::Root {
            return Err("not a directory".into());
        }
        if name == ".." {
            return Ok(PlumbNode::Root);
        }
        match name {
            "send" => Ok(PlumbNode::Send),
            "rules" => Ok(PlumbNode::Rules),
            other if self.ports.contains_key(other) => Ok(PlumbNode::Port(String::from(other))),
            _ => Err("file does not exist".into()),
        }
    }

    fn open(&mut self, f: &Self::File, mode: u8, _uname: &str) -> SrvResult<()> {
        if *f == PlumbNode::Rules && (mode & ninep::OTRUNC != 0) {
            self.rules_text.clear();
        }
        Ok(())
    }

    fn read(&mut self, f: &Self::File, offset: u64, buf: &mut [u8]) -> SrvResult<usize> {
        match f {
            PlumbNode::Rules => {
                let bytes = self.rules_text.as_bytes();
                let start = usize::try_from(offset).unwrap_or(bytes.len());
                if start >= bytes.len() {
                    return Ok(0);
                }
                let n = (bytes.len() - start).min(buf.len());
                buf[..n].copy_from_slice(&bytes[start..start + n]);
                Ok(n)
            }
            PlumbNode::Port(name) => {
                if let Some(q) = self.ports.get_mut(name)
                    && let Some(msg) = q.msgs.pop_front()
                {
                    let n = msg.len().min(buf.len());
                    buf[..n].copy_from_slice(&msg[..n]);
                    return Ok(n);
                }
                Ok(0)
            }
            _ => Err("permission denied".into()),
        }
    }

    fn read_async(&mut self, tag: u16, f: &Self::File, offset: u64, buf: &mut [u8]) -> SrvResult<ReadStatus> {
        match f {
            PlumbNode::Port(name) => {
                let q = self.ports.get_mut(name).ok_or("port gone")?;
                if let Some(msg) = q.msgs.pop_front() {
                    let n = msg.len().min(buf.len());
                    buf[..n].copy_from_slice(&msg[..n]);
                    Ok(ReadStatus::Ready(n))
                } else {
                    q.waiters.push_back((tag, buf.len()));
                    Ok(ReadStatus::Pending)
                }
            }
            _ => Ok(ReadStatus::Ready(self.read(f, offset, buf)?)),
        }
    }

    fn flush_tag(&mut self, oldtag: u16) {
        for q in self.ports.values_mut() {
            q.waiters.retain(|&(t, _)| t != oldtag);
        }
    }

    fn drain_replies(&mut self) -> Vec<(u16, SrvResult<Vec<u8>>)> {
        core::mem::take(&mut self.ready)
    }

    fn dirent(&mut self, dir: &Self::File, index: usize) -> Option<Stat> {
        if *dir != PlumbNode::Root {
            return None;
        }
        match index {
            0 => Some(self.stat_for(&PlumbNode::Rules)),
            1 => Some(self.stat_for(&PlumbNode::Send)),
            n => {
                let name = self.ports.keys().nth(n - 2)?;
                Some(self.stat_for(&PlumbNode::Port(name.clone())))
            }
        }
    }

    fn write(&mut self, f: &Self::File, offset: u64, data: &[u8], _uname: &str) -> SrvResult<usize> {
        match f {
            PlumbNode::Send => {
                let (msg, _) = PlumbMsg::unpack(data).ok_or("malformed plumb message")?;
                let route = self
                    .rules
                    .evaluate(&msg, &LiveFsProbe)
                    .ok_or("no matching plumb rule")?;
                match route {
                    Route::Port { port, msg } => self.deliver(&port, &msg),
                    Route::Start { cmd, wdir } => spawn_command(&cmd, &wdir),
                }
                Ok(data.len())
            }
            PlumbNode::Rules => {
                let s = core::str::from_utf8(data).map_err(|_| "rules must be utf-8")?;
                let mut text = if offset == 0 {
                    String::new()
                } else {
                    self.rules_text.clone()
                };
                text.push_str(s);
                self.reload_rules(text);
                Ok(data.len())
            }
            _ => Err("permission denied".into()),
        }
    }

    fn stat(&mut self, f: &Self::File) -> SrvResult<Stat> {
        Ok(self.stat_for(f))
    }
}

struct PipeTransport(Fd);

impl Transport for PipeTransport {
    fn read(&mut self, buf: &mut [u8]) -> SrvResult<usize> {
        r::read(self.0, buf).map_err(|_| "plumber pipe read error".into())
    }

    fn write(&mut self, buf: &[u8]) -> SrvResult<usize> {
        r::write(self.0, buf).map_err(|_| "plumber pipe write error".into())
    }
}

fn spawn_command(cmd: &str, wdir: &str) {
    if let Ok(0) = r::thread::rfork_proc(F::PROC | F::FDG | F::NAMEG | F::NOTEG | F::NOWAIT) {
        if !wdir.is_empty()
            && let Ok(cw) = r::cstr(wdir.as_bytes())
        {
            let _ = r::chdir(&cw);
        }
        let Ok(rc_path) = r::cstr(b"/bin/rc") else {
            r::exits(Some(b"rc"));
        };
        let Ok(c_flag) = r::cstr(b"-c") else {
            r::exits(Some(b"flag"));
        };
        let Ok(c_cmd) = r::cstr(cmd.as_bytes()) else {
            r::exits(Some(b"cmd"));
        };
        let argv = [rc_path.as_c_str(), c_flag.as_c_str(), c_cmd.as_c_str()];
        let _ = r::exec(&rc_path, &argv);
        r::exits(Some(b"exec failed"));
    }
}

fn read_file_str(path: &str) -> Option<String> {
    let c = r::cstr(path.as_bytes()).ok()?;
    let fd = r::open(
        &c,
        OpenMode {
            access: Access::Read,
            flags: OpenFlags::empty(),
        },
    )
    .ok()?;
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match r::read(fd, &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
        }
    }
    let _ = r::close(fd);
    String::from_utf8(out).ok()
}

fn load_include_file(name: &str) -> Option<String> {
    if name.starts_with('/') {
        read_file_str(name)
    } else {
        read_file_str(name).or_else(|| read_file_str(&format!("/sys/lib/plumb/{name}")))
    }
}

fn current_user() -> String {
    read_file_str("/dev/user").map_or_else(|| String::from("eve"), |s| String::from(s.trim()))
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut opts = r::Opts::new(args.iter());
    let mut rules_file: Option<String> = None;
    let mut mount_pt = String::from("/mnt/plumb");
    while let Some(opt) = opts.next() {
        match opt {
            'p' => {
                let v = opts.arg().ok_or("usage: plumber [-p rules] [-m mtpt]")?;
                rules_file = Some(String::from_utf8_lossy(v).into_owned());
            }
            'm' => {
                let v = opts.arg().ok_or("usage: plumber [-p rules] [-m mtpt]")?;
                mount_pt = String::from_utf8_lossy(v).into_owned();
            }
            _ => return Err("usage: plumber [-p rules] [-m mtpt]"),
        }
    }

    let user = current_user();
    let rules_text = rules_file
        .and_then(|p| read_file_str(&p))
        .or_else(|| read_file_str(&format!("/usr/{user}/lib/plumbing")))
        .or_else(|| read_file_str("/sys/lib/plumb/basic"))
        .unwrap_or_else(|| String::from(DEFAULT_RULES));

    let [p0, p1] = r::pipe().map_err(|_| "plumber: pipe failed")?;
    match r::rfork(F::PROC | F::FDG | F::NAMEG | F::NOTEG | F::NOWAIT) {
        Err(_) => {
            let _ = r::close(p0);
            let _ = r::close(p1);
            Err("plumber: rfork failed")
        }
        Ok(0) => {
            let _ = r::close(p0);
            let mut srv = Srv::new(PlumbFs::new(rules_text, user), 32_768);
            let mut tr = PipeTransport(p1);
            let _ = srv.serve(&mut tr);
            let _ = r::close(p1);
            r::exits(None)
        }
        Ok(_) => {
            let _ = r::close(p1);
            // Post to /srv/plumb.<user>
            let srv_path = format!("#s/plumb.{user}");
            if let Ok(csrv) = r::cstr(srv_path.as_bytes()) {
                let _ = r::remove(&csrv);
                if let Ok(sfd) = r::create(
                    &csrv,
                    OpenMode {
                        access: Access::Write,
                        flags: OpenFlags::empty(),
                    },
                    0o660,
                ) {
                    let _ = r::write(sfd, format!("{p0}").as_bytes());
                    let _ = r::close(sfd);
                }
            }
            // Mount on /mnt/plumb
            let cmnt = r::cstr(mount_pt.as_bytes()).map_err(|_| "bad mount point")?;
            let caname = r::cstr(b"").map_err(|_| "bad aname")?;
            let mres = r::mount(p0, None, &cmnt, BindFlags::empty(), &caname);
            let _ = r::close(p0);
            mres.map_err(|_| "plumber: mount failed")
        }
    }
}

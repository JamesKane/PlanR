//! `gefs [-r] [-c] [-f dev] [-m mtpt] [-s srvname] [-u user]`: Plan R's native
//! `CoW` B-epsilon disk file system server (byte-for-byte compatible with 9front).

#![no_std]
#![no_main]
#![allow(clippy::result_large_err)]

extern crate alloc;

use alloc::format;
use alloc::string::String;

use gefs::{BLKSZ, BlockIo, GefsError, GefsFs, GefsStore};
use gefs_cmd::Gefs9p;
use ninep::srv::{Result as SrvResult, Srv, Transport};
use r::{Access, BindFlags, OpenFlags, OpenMode, RforkFlags as F};

r::main!(run);

struct FdBlockIo {
    fd: r::Fd,
    len: u64,
    /// The unit's `ctl` file, where `flush` asks the disk to empty its write
    /// cache. `None` when the device has no sibling `ctl` (a plain file).
    ctl: Option<r::Fd>,
}

impl BlockIo for FdBlockIo {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_block(&mut self, mut addr: u64, buf: &mut [u8; BLKSZ]) -> Result<(), GefsError> {
        let mut done = 0usize;
        while done < BLKSZ {
            let n = r::pread(self.fd, &mut buf[done..], addr).map_err(|_| GefsError::Io)?;
            if n == 0 {
                return Err(GefsError::Io);
            }
            done += n;
            addr += n as u64;
        }
        Ok(())
    }

    fn write_block(&mut self, mut addr: u64, buf: &[u8; BLKSZ]) -> Result<(), GefsError> {
        let mut done = 0usize;
        while done < BLKSZ {
            let n = r::pwrite(self.fd, &buf[done..], addr).map_err(|_| GefsError::Io)?;
            if n == 0 {
                return Err(GefsError::Io);
            }
            done += n;
            addr += n as u64;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), GefsError> {
        let Some(ctl) = self.ctl else {
            return Ok(());
        };
        match r::write(ctl, b"flush") {
            Ok(_) => Ok(()),
            Err(e) => {
                r::eprintln!("gefs: device flush failed: {e}");
                Err(GefsError::Io)
            }
        }
    }
}

struct FdTransport {
    fd: r::Fd,
}

impl Transport for FdTransport {
    fn read(&mut self, buf: &mut [u8]) -> SrvResult<usize> {
        r::read(self.fd, buf).map_err(|e| format!("{e}").into())
    }

    fn write(&mut self, buf: &[u8]) -> SrvResult<usize> {
        r::write(self.fd, buf).map_err(|e| format!("{e}").into())
    }
}

fn current_user() -> String {
    if let Ok(c) = r::cstr(b"/dev/user")
        && let Ok(bytes) = r::read_all(&c)
        && let Ok(s) = core::str::from_utf8(&bytes)
    {
        return String::from(s.trim());
    }
    String::from("eve")
}

fn usage() -> &'static str {
    r::eprintln!("usage: gefs [-r] [-c] [-f dev] [-m mtpt] [-s srvname] [-u user]");
    "usage"
}

#[allow(clippy::too_many_lines)]
fn run(args: r::Args) -> Result<(), &'static str> {
    let mut dev = String::from("/dev/sdF0/fs");
    let mut mtpt: Option<String> = None;
    let mut srvname: Option<String> = None;
    let mut ream = false;
    let mut check_only = false;
    let mut ream_user = current_user();

    let mut it = args.iter().skip(1);
    while let Some(arg) = it.next() {
        let Ok(s) = core::str::from_utf8(arg) else {
            return Err("bad utf8 arg");
        };
        match s {
            "-r" => ream = true,
            "-c" => check_only = true,
            "-f" => {
                let Some(v) = it.next().and_then(|b| core::str::from_utf8(b).ok()) else {
                    return Err(usage());
                };
                dev = String::from(v);
            }
            "-m" => {
                let Some(v) = it.next().and_then(|b| core::str::from_utf8(b).ok()) else {
                    return Err(usage());
                };
                mtpt = Some(String::from(v));
            }
            "-s" => {
                let Some(v) = it.next().and_then(|b| core::str::from_utf8(b).ok()) else {
                    return Err(usage());
                };
                srvname = Some(String::from(v));
            }
            "-u" => {
                let Some(v) = it.next().and_then(|b| core::str::from_utf8(b).ok()) else {
                    return Err(usage());
                };
                ream_user = String::from(v);
            }
            _ => return Err(usage()),
        }
    }

    let dev_c = r::cstr(dev.as_bytes()).map_err(|_| "bad device path")?;
    let open_mode = OpenMode {
        access: if check_only && !ream {
            Access::Read
        } else {
            Access::ReadWrite
        },
        flags: OpenFlags::empty(),
    };
    let dev_fd = r::open(&dev_c, open_mode).map_err(|e| {
        r::eprintln!("gefs: open {dev}: {e}");
        "open failed"
    })?;
    let dir = r::dirfstat(dev_fd).map_err(|e| {
        r::eprintln!("gefs: stat {dev}: {e}");
        "stat failed"
    })?;
    let ctl = dev
        .rsplit_once('/')
        .and_then(|(unit, _)| r::cstr(format!("{unit}/ctl").as_bytes()).ok())
        .and_then(|c| {
            r::open(
                &c,
                OpenMode {
                    access: Access::Write,
                    flags: OpenFlags::empty(),
                },
            )
            .ok()
        });
    let io = FdBlockIo {
        fd: dev_fd,
        len: dir.length,
        ctl,
    };

    if ream {
        let store = GefsStore::ream(io, &ream_user).map_err(|e| {
            r::eprintln!("gefs: ream {dev}: {e}");
            "ream failed"
        })?;
        r::println!("gefs: reamed {dev} ({} arenas)", store.arenas.len());
        if mtpt.is_none() && srvname.is_none() {
            let _ = r::close(dev_fd);
            return Ok(());
        }
        return serve_store(dev_fd, store, mtpt, srvname);
    }

    if check_only {
        let mut store = GefsStore::load(io).map_err(|e| {
            r::eprintln!("gefs: load {dev}: {e}");
            "load failed"
        })?;
        let rep = store.check().map_err(|e| {
            r::eprintln!("gefs: check {dev}: {e}");
            "check failed"
        })?;
        r::println!(
            "gefs: {dev}: ok ({} arenas, {} snaps, {} meta, {} data, {} KiB free)",
            rep.arenas,
            rep.snapshots,
            rep.meta_blocks,
            rep.data_blocks,
            rep.free_bytes >> 10
        );
        let _ = r::close(dev_fd);
        return Ok(());
    }

    if mtpt.is_none() && srvname.is_none() {
        mtpt = Some(String::from("/n/gefs"));
    }
    let store = GefsStore::load(io).map_err(|e| {
        r::eprintln!("gefs: load {dev}: {e}");
        "load failed"
    })?;
    serve_store(dev_fd, store, mtpt, srvname)
}

/// How often the background syncer commits whatever is still unwritten.
const SYNC_INTERVAL_MS: u64 = 30_000;

/// Starts a process that writes `sync` to the file system's `adm/ctl` every
/// [`SYNC_INTERVAL_MS`], so data written to a long-open file reaches the disk
/// without waiting for a clunk. It is a client like any other: it mounts the
/// posted pipe in a namespace of its own, and ends when the server does.
fn spawn_syncer(srv_path: &str, server_end: r::Fd) {
    let Ok(srv_c) = r::cstr(srv_path.as_bytes()) else {
        return;
    };
    match r::rfork(F::PROC | F::NAMEG | F::FDG | F::NOTEG) {
        Ok(0) => {}
        _ => return,
    }
    let _ = r::close(server_end);
    let mut ctl: Option<r::Fd> = None;
    loop {
        let _ = r::sleep(SYNC_INTERVAL_MS);
        if ctl.is_none() {
            let Ok(sfd) = r::open(
                &srv_c,
                OpenMode {
                    access: Access::ReadWrite,
                    flags: OpenFlags::empty(),
                },
            ) else {
                continue;
            };
            // `/n` is made by the image; the namespace is private, so what
            // this shadows is invisible to everyone else.
            let mounted = r::mount(sfd, None, c"/n", BindFlags::empty(), c"adm").is_ok();
            let _ = r::close(sfd);
            if !mounted {
                continue;
            }
            ctl = r::open(
                c"/n/ctl",
                OpenMode {
                    access: Access::Write,
                    flags: OpenFlags::empty(),
                },
            )
            .ok();
        }
        if let Some(fd) = ctl
            && r::write(fd, b"sync").is_err()
        {
            // The server went away, or the mount did: stop.
            r::exits(None);
        }
    }
}

fn serve_store(
    dev_fd: r::Fd,
    store: GefsStore<FdBlockIo>,
    mtpt: Option<String>,
    srvname: Option<String>,
) -> Result<(), &'static str> {
    let gfs = GefsFs::new(store).map_err(|_| "gefs init failed")?;
    let pipe = r::pipe().map_err(|_| "pipe failed")?;

    if r::rfork(F::FDG | F::PROC | F::NAMEG | F::NOTEG).map_err(|_| "rfork failed")? == 0 {
        let _ = r::close(pipe[0]);
        let mut srv = Srv::new(Gefs9p::new(gfs), 16384);
        let mut t = FdTransport { fd: pipe[1] };
        if let Err(e) = srv.serve(&mut t) {
            r::eprintln!("gefs: server stopped: {e}");
        }
        if let Err(e) = srv.fs.sync_if_dirty() {
            r::eprintln!("gefs: final sync failed: {e}");
        }
        r::exits(None);
    }

    let _ = r::close(pipe[1]);
    let _ = r::close(dev_fd);
    if let Some(name) = srvname {
        let srv_path = format!("#s/{name}");
        let srv_c = r::cstr(srv_path.as_bytes()).map_err(|_| "bad srv path")?;
        let sfd = r::create(
            &srv_c,
            OpenMode {
                access: Access::Write,
                flags: OpenFlags::empty(),
            },
            0o666,
        )
        .map_err(|_| "create /srv entry failed")?;
        let fd_txt = format!("{}", pipe[0]);
        let _ = r::write(sfd, fd_txt.as_bytes());
        let _ = r::close(sfd);
        // Only the root is never unmounted: the syncer is a client of the
        // server and would keep a scratch gefs alive after its last unmount.
        if name == "boot" {
            spawn_syncer(&srv_path, pipe[0]);
        }
    }
    if let Some(dir) = mtpt {
        let dir_c = r::cstr(dir.as_bytes()).map_err(|_| "bad mountpoint")?;
        let aname = r::cstr(b"").expect("cstr");
        r::mount(pipe[0], None, &dir_c, BindFlags::CREATE, &aname).map_err(|_| "mount failed")?;
    }
    let _ = r::close(pipe[0]);
    Ok(())
}

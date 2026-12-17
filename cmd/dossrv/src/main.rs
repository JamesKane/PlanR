//! `dossrv [-r] [-f dev] [-m mtpt] [-s srvname]`: Plan R FAT32 9P2000 server.

#![no_std]
#![no_main]
#![allow(clippy::result_large_err)]

extern crate alloc;

use alloc::format;
use alloc::string::String;

use dossrv::DosFs;
use fat::{BlockIo, FatError};
use ninep::srv::{Result as SrvResult, Srv, Transport};
use r::{Access, BindFlags, OpenFlags, OpenMode, RforkFlags as F};

r::main!(run);

struct FdBlockIo {
    fd: r::Fd,
}

impl BlockIo for FdBlockIo {
    fn read_at(&mut self, mut offset: u64, buf: &mut [u8]) -> Result<(), FatError> {
        let mut done = 0usize;
        while done < buf.len() {
            let n = r::pread(self.fd, &mut buf[done..], offset).map_err(|_| FatError::Io)?;
            if n == 0 {
                return Err(FatError::Io);
            }
            done += n;
            offset += n as u64;
        }
        Ok(())
    }

    fn write_at(&mut self, mut offset: u64, buf: &[u8]) -> Result<(), FatError> {
        let mut done = 0usize;
        while done < buf.len() {
            let n = r::pwrite(self.fd, &buf[done..], offset).map_err(|_| FatError::Io)?;
            if n == 0 {
                return Err(FatError::Io);
            }
            done += n;
            offset += n as u64;
        }
        Ok(())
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

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut dev = String::from("/dev/sdF0/esp");
    let mut mtpt: Option<String> = None;
    let mut srvname: Option<String> = None;
    let mut readonly = false;

    let mut it = args.iter().skip(1);
    while let Some(arg) = it.next() {
        let Ok(s) = core::str::from_utf8(arg) else {
            return Err("bad utf8 arg");
        };
        match s {
            "-r" => readonly = true,
            "-f" => {
                let Some(v) = it.next().and_then(|b| core::str::from_utf8(b).ok()) else {
                    r::eprintln!("usage: dossrv [-r] [-f dev] [-m mtpt] [-s srvname]");
                    return Err("usage");
                };
                dev = String::from(v);
            }
            "-m" => {
                let Some(v) = it.next().and_then(|b| core::str::from_utf8(b).ok()) else {
                    r::eprintln!("usage: dossrv [-r] [-f dev] [-m mtpt] [-s srvname]");
                    return Err("usage");
                };
                mtpt = Some(String::from(v));
            }
            "-s" => {
                let Some(v) = it.next().and_then(|b| core::str::from_utf8(b).ok()) else {
                    r::eprintln!("usage: dossrv [-r] [-f dev] [-m mtpt] [-s srvname]");
                    return Err("usage");
                };
                srvname = Some(String::from(v));
            }
            _ => {
                r::eprintln!("usage: dossrv [-r] [-f dev] [-m mtpt] [-s srvname]");
                return Err("usage");
            }
        }
    }
    if mtpt.is_none() && srvname.is_none() {
        mtpt = Some(String::from("/n/dos"));
    }

    let dev_c = r::cstr(dev.as_bytes()).map_err(|_| "bad device path")?;
    let mode = OpenMode {
        access: if readonly { Access::Read } else { Access::ReadWrite },
        flags: OpenFlags::empty(),
    };
    let dev_fd = match r::open(&dev_c, mode) {
        Ok(fd) => fd,
        Err(_) if !readonly => {
            readonly = true;
            r::open(
                &dev_c,
                OpenMode {
                    access: Access::Read,
                    flags: OpenFlags::empty(),
                },
            )
            .map_err(|_| "cannot open fat device")?
        }
        Err(_) => return Err("cannot open fat device"),
    };

    let dos = DosFs::open(FdBlockIo { fd: dev_fd }, readonly, current_user()).map_err(|_| "not a FAT32 volume")?;
    let pipe = r::pipe().map_err(|_| "pipe failed")?;

    if r::rfork(F::FDG | F::PROC | F::NAMEG | F::NOTEG).map_err(|_| "rfork failed")? == 0 {
        let _ = r::close(pipe[0]);
        let mut srv = Srv::new(dos, 8192);
        let mut t = FdTransport { fd: pipe[1] };
        let _ = srv.serve(&mut t);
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
    }
    if let Some(dir) = mtpt {
        let dir_c = r::cstr(dir.as_bytes()).map_err(|_| "bad mountpoint")?;
        let aname = r::cstr(b"").expect("cstr");
        r::mount(pipe[0], None, &dir_c, BindFlags::CREATE, &aname).map_err(|_| "mount failed")?;
    }
    let _ = r::close(pipe[0]);
    Ok(())
}

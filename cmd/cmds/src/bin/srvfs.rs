//! `srvfs`: post a local directory tree as a 9P service in `/srv` (`srvfs(4)`).
//!
//! Usage: `srvfs [-p perm] srvname path`

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use cmds::localfs::{DualFdTransport, LocalFs};
use ninep::srv::Srv;
use r::{Access, OpenFlags, OpenMode, RforkFlags as F};

r::main!(run);

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut opts = r::Opts::new(args.iter());
    let mut perm: u32 = 0o666;
    while let Some(opt) = opts.next() {
        match opt {
            'p' => {
                let v = opts.arg().ok_or("usage: srvfs [-p perm] srvname path")?;
                perm = core::str::from_utf8(v)
                    .ok()
                    .and_then(|s| u32::from_str_radix(s, 8).ok())
                    .ok_or("bad octal -p perm")?;
            }
            'd' => {} // accepted for compatibility
            _ => return Err("usage: srvfs [-p perm] srvname path"),
        }
    }

    let rest: Vec<String> = opts
        .rest()
        .into_iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();
    if rest.len() != 2 {
        r::eprintln!("usage: srvfs [-p perm] srvname path");
        return Err("usage");
    }
    let srvname = &rest[0];
    let path = &rest[1];

    let [p0, p1] = r::pipe().map_err(|_| "srvfs: pipe failed")?;
    match r::rfork(F::PROC | F::FDG | F::NAMEG | F::NOTEG | F::NOWAIT) {
        Err(_) => {
            let _ = r::close(p0);
            let _ = r::close(p1);
            Err("srvfs: rfork failed")
        }
        Ok(0) => {
            let _ = r::close(p0);
            let mut srv = Srv::new(LocalFs::new(path), 32_768);
            let mut tr = DualFdTransport { rfd: p1, wfd: p1 };
            let _ = srv.serve(&mut tr);
            let _ = r::close(p1);
            r::exits(None)
        }
        Ok(_) => {
            let _ = r::close(p1);
            let srv_path = format!("#s/{srvname}");
            let csrv = r::cstr(srv_path.as_bytes()).map_err(|_| "bad srvname")?;
            let _ = r::remove(&csrv);
            let sfd = r::create(
                &csrv,
                OpenMode {
                    access: Access::Write,
                    flags: OpenFlags::empty(),
                },
                perm,
            )
            .map_err(|_| "srvfs: create #s entry failed")?;
            let num = format!("{p0}");
            let wr = r::write(sfd, num.as_bytes());
            let _ = r::close(sfd);
            let _ = r::close(p0);
            wr.map(drop).map_err(|_| "srvfs: post fd failed")
        }
    }
}

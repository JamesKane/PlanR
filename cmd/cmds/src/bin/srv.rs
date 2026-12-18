//! `srv`: dial a 9P network address and post the connection in `/srv` (and
//! optionally mount it).
//!
//! Usage: `srv [-m] [-c] [-q] addr [srvname [mtpt]]`

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use r::{Access, BindFlags, OpenFlags, OpenMode};

r::main!(run);

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut opts = r::Opts::new(args.iter());
    let mut do_mount = false;
    let mut create_flag = false;
    let mut quiet = false;

    while let Some(opt) = opts.next() {
        match opt {
            'm' => do_mount = true,
            'c' => create_flag = true,
            'q' => quiet = true,
            'a' | 'e' => {} // accepted for Plan 9 script compatibility
            _ => return Err("usage: srv [-mcqa] addr [srvname [mtpt]]"),
        }
    }

    let rest: Vec<String> = opts
        .rest()
        .into_iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();
    let Some(addr) = rest.first() else {
        r::eprintln!("usage: srv [-mcq] addr [srvname [mtpt]]");
        return Err("usage");
    };

    let default_name = addr.rsplit('!').next().unwrap_or(addr.as_str()).to_string();
    let srvname = rest.get(1).cloned().unwrap_or(default_name);
    let mtpt = rest.get(2).cloned().unwrap_or_else(|| format!("/n/{srvname}"));

    let dial_addr = r::dial::netmkaddr(addr, Some("net"), Some("9fs"));
    let conn = r::dial::dial(&dial_addr, None).map_err(|_| "srv: dial failed")?;
    let data_fd = conn.into_data();

    let srv_path = format!("#s/{srvname}");
    let csrv = r::cstr(srv_path.as_bytes()).map_err(|_| "bad srv name")?;
    let _ = r::remove(&csrv);
    let sfd = r::create(
        &csrv,
        OpenMode {
            access: Access::Write,
            flags: OpenFlags::empty(),
        },
        0o666,
    )
    .map_err(|_| "srv: create #s entry failed")?;
    let fd_str = format!("{data_fd}");
    let write_res = r::write(sfd, fd_str.as_bytes());
    let _ = r::close(sfd);
    if write_res.is_err() {
        let _ = r::close(data_fd);
        return Err("srv: post fd failed");
    }
    if !quiet {
        r::eprintln!("post... /srv/{srvname}");
    }

    if do_mount {
        let cmt = r::cstr(mtpt.as_bytes()).map_err(|_| "bad mtpt")?;
        let flags = if create_flag {
            BindFlags::CREATE
        } else {
            BindFlags::empty()
        };
        let mres = r::mount(data_fd, None, &cmt, flags, c"");
        let _ = r::close(data_fd);
        mres.map_err(|_| "srv: mount failed")?;
    } else {
        let _ = r::close(data_fd);
    }
    Ok(())
}

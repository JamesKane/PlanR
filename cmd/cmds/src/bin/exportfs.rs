//! `exportfs`: Plan R 9P2000 network filesystem exporter (`exportfs(4)`).
//!
//! Exports a local directory tree (including `/net`!) over TLS 1.3 + `p9r1`
//! PAKE authentication (or raw 9P2000 with `-A` when already wrapped in a
//! secure transport like `cpu`).
//!
//! Usage:
//! - `exportfs [-r root] [-a addr] [-p pass] [-u user] [-D dom] [-A] [-1]`

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

use auth::{derive_user_key, p9r1_direct_server};
use cmds::devtls::{self, FdIo};
use cmds::localfs::{DualFdTransport, LocalFs};
use ninep::srv::Srv;
use r::RforkFlags as F;
use sec::tls::{ServerConfig, server_handshake};

r::main!(run);

fn read_tree_line(fd: r::Fd) -> Result<String, &'static str> {
    let mut out = Vec::new();
    let mut b = [0u8; 1];
    while out.len() < 512 {
        let n = r::read(fd, &mut b).map_err(|_| "exportfs: read tree failed")?;
        if n == 0 || b[0] == b'\n' {
            break;
        }
        out.push(b[0]);
    }
    String::from_utf8(out).map_err(|_| "exportfs: bad utf8 tree")
}

fn serve_conn(
    rfd: r::Fd,
    wfd: r::Fd,
    fixed_root: Option<&str>,
    no_auth: bool,
    expect_user: &str,
    k_u: [u8; 32],
) -> Result<(), &'static str> {
    if no_auth {
        // `run` has already insisted on -r for this mode.
        let root = fixed_root.ok_or("exportfs: -A needs -r")?;
        let mut srv = Srv::new(LocalFs::new(root), 32_768);
        let mut tr = DualFdTransport { rfd, wfd };
        let _ = srv.serve(&mut tr);
        return Ok(());
    }

    let mut ent_auth = [0u8; 60];
    let mut ent_tls = [0u8; 64];
    r::getrandom(&mut ent_auth).map_err(|_| "no randomness: refusing to continue")?;
    r::getrandom(&mut ent_tls).map_err(|_| "no randomness: refusing to continue")?;

    let mut io = FdIo(rfd);
    let ai = p9r1_direct_server(&mut io, "exportfs", &ent_auth, |_dom, u| {
        if expect_user.is_empty() || u == expect_user {
            Ok(k_u)
        } else {
            Err("exportfs: unauthorized user")
        }
    })
    .inspect_err(|_| {
        // Slow down guessing: a failed attempt holds its connection a while.
        let _ = r::sleep(cmds::creds::AUTH_FAIL_DELAY_MS);
    })?;
    let tls_cfg = ServerConfig {
        cert_chain_der: Vec::new(),
        signing_key: None,
        psk: Some((b"p9r1-exportfs".to_vec(), ai.secret.to_vec())),
        alpn: Vec::new(),
    };
    let secrets = server_handshake(&mut io, &tls_cfg, &ent_tls)?;
    let (tls_data, tls_ctl) = devtls::attach(rfd, &secrets)?;
    if rfd > 2 {
        let _ = r::close(rfd);
    }

    let req_tree = read_tree_line(tls_data)?;
    // What a client may ask for is only ever a place under the root the
    // operator chose with -r.
    let root = fixed_root.ok_or("exportfs: no -r root")?;
    let Some(tree) = cmds::confine(root, req_tree.trim()) else {
        let _ = r::write(tls_data, b"ERR bad tree\n");
        return Err("exportfs: client asked for a tree outside the root");
    };
    let _ = r::write(tls_data, b"OK\n");

    let mut srv = Srv::new(LocalFs::new(&tree), 32_768);
    let mut tr = DualFdTransport {
        rfd: tls_data,
        wfd: tls_data,
    };
    let _ = srv.serve(&mut tr);
    let _ = r::write(tls_ctl, b"alert 1 0");
    let _ = r::close(tls_data);
    let _ = r::close(tls_ctl);
    Ok(())
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut opts = r::Opts::new(args.iter());
    let mut fixed_root: Option<String> = None;
    let mut listen_addr: Option<String> = None;
    let mut user = cmds::creds::default_user();
    let mut pass_arg: Option<String> = None;
    let mut dom = String::from("planr.local");
    let mut no_auth = false;
    let mut once = false;

    while let Some(opt) = opts.next() {
        match opt {
            'r' => {
                let v = opts
                    .arg()
                    .ok_or("usage: exportfs [-r root] [-a addr] [-p pass] [-u user] [-A] [-1]")?;
                fixed_root = Some(String::from_utf8_lossy(v).into_owned());
            }
            'a' => {
                let v = opts.arg().ok_or("usage: exportfs [-a addr]")?;
                listen_addr = Some(String::from_utf8_lossy(v).into_owned());
            }
            'u' => {
                let v = opts.arg().ok_or("usage: exportfs [-u user]")?;
                user = String::from_utf8_lossy(v).into_owned();
            }
            'p' => {
                let v = opts.arg().ok_or("usage: exportfs [-p pass]")?;
                pass_arg = Some(String::from_utf8_lossy(v).into_owned());
            }
            'D' => {
                let v = opts.arg().ok_or("usage: exportfs [-D dom]")?;
                dom = String::from_utf8_lossy(v).into_owned();
            }
            'A' => no_auth = true,
            '1' => once = true,
            _ => return Err("usage: exportfs [-r root] [-a addr] [-p pass] [-u user] [-D dom] [-A] [-1]"),
        }
    }

    // Say what is exported: there is no default root.
    if fixed_root.is_none() {
        r::eprintln!("exportfs: -r root is required (-r / exports everything)");
        return Err("-r needed");
    }
    let k_u = if no_auth {
        // No authentication: never the whole tree, and said out loud.
        if fixed_root.as_deref() == Some("/") {
            r::eprintln!("exportfs: -A: refusing to export / without authentication");
            return Err("-A with -r /");
        }
        r::eprintln!("exportfs: -A: anyone who can connect can read and write under the exported root");
        [0u8; 32]
    } else {
        let pass = cmds::creds::password(pass_arg.as_deref())?;
        derive_user_key(pass.as_bytes(), &dom, &user)
    };

    if let Some(addr) = listen_addr {
        let listener = r::dial::announce(&addr).map_err(|_| "exportfs: announce failed")?;
        loop {
            let conn = listener.accept().map_err(|_| "exportfs: accept failed")?;
            let fd = conn.into_data();
            if once {
                drop(listener);
                return serve_conn(fd, fd, fixed_root.as_deref(), no_auth, &user, k_u);
            }
            match r::rfork(F::PROC | F::FDG | F::NOWAIT) {
                Ok(0) => {
                    drop(listener);
                    let res = serve_conn(fd, fd, fixed_root.as_deref(), no_auth, &user, k_u);
                    r::exits(res.err().map(str::as_bytes))
                }
                Ok(_) | Err(_) => {
                    let _ = r::close(fd);
                }
            }
        }
    }

    // Invoked on stdin/stdout (e.g., via `listen` or `cpu`).
    serve_conn(0, 1, fixed_root.as_deref(), no_auth, &user, k_u)
}

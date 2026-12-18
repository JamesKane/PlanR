//! `import`: mount a remote Plan R namespace tree (including `/net`) served
//! by `exportfs` over TLS 1.3 + `p9r1` PAKE (`import(4)`).
//!
//! Usage: `import [-a|-b|-c] [-p pass] [-u user] [-D dom] [-A] host remotetree [mtpt]`

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use auth::{derive_user_key, p9r1_direct_client};
use cmds::devtls::{self, FdIo};
use r::BindFlags;
use sec::tls::{ClientConfig, client_handshake};

r::main!(run);

#[allow(clippy::too_many_lines)]
fn run(args: r::Args) -> Result<(), &'static str> {
    let mut opts = r::Opts::new(args.iter());
    let mut bind_bits: u64 = 0;
    let mut user = cmds::creds::default_user();
    let mut pass_arg: Option<String> = None;
    let mut dom = String::from("planr.local");
    let mut no_auth = false;

    while let Some(opt) = opts.next() {
        match opt {
            'a' => bind_bits |= BindFlags::AFTER.bits(),
            'b' => bind_bits |= BindFlags::BEFORE.bits(),
            'c' => bind_bits |= BindFlags::CREATE.bits(),
            'u' => {
                let v = opts
                    .arg()
                    .ok_or("usage: import [-abcA] [-u user] [-p pass] host tree [mtpt]")?;
                user = String::from_utf8_lossy(v).into_owned();
            }
            'p' => {
                let v = opts
                    .arg()
                    .ok_or("usage: import [-abcA] [-u user] [-p pass] host tree [mtpt]")?;
                pass_arg = Some(String::from_utf8_lossy(v).into_owned());
            }
            'D' => {
                let v = opts
                    .arg()
                    .ok_or("usage: import [-abcA] [-u user] [-p pass] host tree [mtpt]")?;
                dom = String::from_utf8_lossy(v).into_owned();
            }
            'A' => no_auth = true,
            _ => return Err("usage: import [-abcA] [-u user] [-p pass] [-D dom] host remotetree [mtpt]"),
        }
    }

    let rest: Vec<String> = opts
        .rest()
        .into_iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();
    if rest.len() < 2 {
        r::eprintln!("usage: import [-abcA] [-u user] [-p pass] host remotetree [mtpt]");
        return Err("usage");
    }
    let host = &rest[0];
    let remote_tree = &rest[1];
    let mtpt = rest.get(2).map_or(remote_tree.as_str(), String::as_str);

    let dial_addr = r::dial::netmkaddr(host, Some("tcp"), Some("exportfs"));
    let conn = r::dial::dial(&dial_addr, None).map_err(|_| "import: dial failed")?;
    let tcp_fd = conn.into_data();

    let (mount_fd, tls_ctl) = if no_auth {
        (tcp_fd, None)
    } else {
        let pass = cmds::creds::password(pass_arg.as_deref())?;
        let k_u = derive_user_key(pass.as_bytes(), &dom, &user);
        let mut ent_auth = [0u8; 60];
        let mut ent_tls = [0u8; 96];
        r::getrandom(&mut ent_auth).map_err(|_| "no randomness: refusing to continue")?;
        r::getrandom(&mut ent_tls).map_err(|_| "no randomness: refusing to continue")?;

        let mut io = FdIo(tcp_fd);
        let ai = match p9r1_direct_client(&mut io, &dom, &user, "exportfs", &k_u, &ent_auth) {
            Ok(a) => a,
            Err(e) => {
                let _ = r::close(tcp_fd);
                return Err(e);
            }
        };
        let tls_cfg = ClientConfig {
            psk: Some((b"p9r1-exportfs".to_vec(), ai.secret.to_vec())),
            ..ClientConfig::default()
        };
        let secrets = match client_handshake(&mut io, &tls_cfg, &ent_tls) {
            Ok(s) => s,
            Err(e) => {
                let _ = r::close(tcp_fd);
                return Err(e);
            }
        };
        let (tls_data, ctl) = match devtls::attach(tcp_fd, &secrets) {
            Ok(p) => p,
            Err(e) => {
                let _ = r::close(tcp_fd);
                return Err(e);
            }
        };
        let _ = r::close(tcp_fd);

        let req = format!("{remote_tree}\n");
        if r::write(tls_data, req.as_bytes()).is_err() {
            let _ = r::close(tls_data);
            let _ = r::close(ctl);
            return Err("import: send tree request failed");
        }
        let mut ack = [0u8; 16];
        let n = r::read(tls_data, &mut ack).map_err(|_| "import: read tree ack failed")?;
        if !ack[..n].starts_with(b"OK") {
            let _ = r::close(tls_data);
            let _ = r::close(ctl);
            return Err("import: remote rejected tree");
        }
        (tls_data, Some(ctl))
    };

    let cmt = r::cstr(mtpt.as_bytes()).map_err(|_| "import: bad mtpt")?;
    let flags = BindFlags::from_bits(bind_bits).unwrap_or_else(BindFlags::empty);
    let res = r::mount(mount_fd, None, &cmt, flags, c"");
    let _ = r::close(mount_fd);
    if let Some(c) = tls_ctl {
        let _ = r::close(c);
    }
    res.map_err(|_| "import: mount failed")
}

//! `auth/secstore`: Plan R encrypted secret vault client (`secstore(1)`).
//!
//! Connects to `auth/secstored`, authenticates via `p9r1` X25519 PAKE, wraps
//! the session in TLS 1.3 external-PSK over `#a/tls`, and retrieves (`-g`) or
//! uploads (`-P`) an encrypted secret file.
//!
//! Usage: `auth/secstore [-s addr] [-u user] [-p pass] [-D dom] (-g name | -P name)`

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use auth::{AuthIo, derive_user_key, p9r1_direct_client};
use r::{Access, OpenFlags, OpenMode};
use sec::tls::{ClientConfig, TlsIo, TlsSecrets, client_handshake, encode_hex};

r::main!(run);

const RDWR: OpenMode = OpenMode {
    access: Access::ReadWrite,
    flags: OpenFlags::empty(),
};

struct FdWrap(r::Fd);

impl AuthIo for FdWrap {
    fn read_exact(&mut self, mut buf: &mut [u8]) -> Result<(), &'static str> {
        while !buf.is_empty() {
            let n = r::read(self.0, buf).map_err(|_| "secstore: read failed")?;
            if n == 0 {
                return Err("secstore: eof");
            }
            buf = &mut buf[n..];
        }
        Ok(())
    }

    fn write_all(&mut self, mut buf: &[u8]) -> Result<(), &'static str> {
        while !buf.is_empty() {
            let n = r::write(self.0, buf).map_err(|_| "secstore: write failed")?;
            if n == 0 {
                return Err("secstore: short write");
            }
            buf = &buf[n..];
        }
        Ok(())
    }
}

impl TlsIo for FdWrap {
    fn read_bytes(&mut self, buf: &mut [u8]) -> Result<usize, &'static str> {
        r::read(self.0, buf).map_err(|_| "secstore: tls read failed")
    }

    fn write_bytes(&mut self, buf: &[u8]) -> Result<usize, &'static str> {
        r::write(self.0, buf).map_err(|_| "secstore: tls write failed")
    }
}

fn attach_devtls(tcp_fd: r::Fd, secrets: &TlsSecrets) -> Result<(r::Fd, r::Fd), &'static str> {
    let ctl = r::open(c"#a/tls/clone", RDWR).map_err(|_| "open #a/tls/clone failed")?;
    let mut b = [0u8; 32];
    let n = r::read(ctl, &mut b).map_err(|_| "read #a/tls/clone failed")?;
    let conv = core::str::from_utf8(&b[..n]).unwrap_or("0").trim();
    let fd_cmd = format!("fd {tcp_fd} 0x0304");
    let sec_cmd = format!(
        "secret {} {} {} {} {}",
        secrets.suite.name(),
        encode_hex(&secrets.tx_key),
        encode_hex(&secrets.tx_iv),
        encode_hex(&secrets.rx_key),
        encode_hex(&secrets.rx_iv),
    );
    if r::write(ctl, fd_cmd.as_bytes()).is_err()
        || r::write(ctl, sec_cmd.as_bytes()).is_err()
        || r::write(ctl, b"opened").is_err()
    {
        let _ = r::close(ctl);
        return Err("devtls setup failed");
    }
    let dp = format!("#a/tls/{conv}/data");
    let cdp = r::cstr(dp.as_bytes()).map_err(|_| "bad tls data path")?;
    let Ok(data) = r::open(&cdp, RDWR) else {
        let _ = r::close(ctl);
        return Err("open #a/tls data failed");
    };
    Ok((data, ctl))
}

fn read_line(fd: r::Fd) -> Result<String, &'static str> {
    let mut out = Vec::new();
    let mut ch = [0u8; 1];
    while out.len() < 512 {
        let n = r::read(fd, &mut ch).map_err(|_| "read line failed")?;
        if n == 0 || ch[0] == b'\n' {
            break;
        }
        out.push(ch[0]);
    }
    String::from_utf8(out).map_err(|_| "non-utf8 reply")
}

#[allow(clippy::too_many_lines)]
fn run(args: r::Args) -> Result<(), &'static str> {
    let mut opts = r::Opts::new(args.iter());
    let mut addr = String::from("tcp!127.0.0.1!5356");
    let mut user = cmds::creds::default_user();
    let mut pass_arg: Option<String> = None;
    let mut dom = String::from("planr.local");
    let mut get_name: Option<String> = None;
    let mut put_name: Option<String> = None;

    while let Some(opt) = opts.next() {
        match opt {
            's' => {
                let v = opts
                    .arg()
                    .ok_or("usage: auth/secstore [-s addr] [-u user] [-p pass] [-D dom] (-g f | -P f)")?;
                addr = String::from_utf8_lossy(v).into_owned();
            }
            'u' => {
                let v = opts
                    .arg()
                    .ok_or("usage: auth/secstore [-s addr] [-u user] [-p pass] [-D dom] (-g f | -P f)")?;
                user = String::from_utf8_lossy(v).into_owned();
            }
            'p' => {
                let v = opts
                    .arg()
                    .ok_or("usage: auth/secstore [-s addr] [-u user] [-p pass] [-D dom] (-g f | -P f)")?;
                pass_arg = Some(String::from_utf8_lossy(v).into_owned());
            }
            'D' => {
                let v = opts
                    .arg()
                    .ok_or("usage: auth/secstore [-s addr] [-u user] [-p pass] [-D dom] (-g f | -P f)")?;
                dom = String::from_utf8_lossy(v).into_owned();
            }
            'g' => {
                let v = opts.arg().ok_or("usage: auth/secstore -g name")?;
                get_name = Some(String::from_utf8_lossy(v).into_owned());
            }
            'P' => {
                let v = opts.arg().ok_or("usage: auth/secstore -P name")?;
                put_name = Some(String::from_utf8_lossy(v).into_owned());
            }
            _ => return Err("usage: auth/secstore [-s addr] [-u user] [-p pass] [-D dom] (-g f | -P f)"),
        }
    }

    let pass = cmds::creds::password(pass_arg.as_deref())?;
    let k_u = derive_user_key(pass.as_bytes(), &dom, &user);
    let dial_addr = r::dial::netmkaddr(&addr, Some("tcp"), Some("secstore"));
    let conn = r::dial::dial(&dial_addr, None).map_err(|_| "secstore: dial failed")?;
    let tcp_fd = conn.into_data();

    let mut ent_auth = [0u8; 60];
    let mut ent_tls = [0u8; 96];
    r::getrandom(&mut ent_auth).map_err(|_| "no randomness: refusing to continue")?;
    r::getrandom(&mut ent_tls).map_err(|_| "no randomness: refusing to continue")?;

    let mut io = FdWrap(tcp_fd);
    let ai = p9r1_direct_client(&mut io, &dom, &user, "secstore", &k_u, &ent_auth)?;
    let tls_cfg = ClientConfig {
        psk: Some((b"p9r1-secstore".to_vec(), ai.secret.to_vec())),
        ..ClientConfig::default()
    };
    let secrets = client_handshake(&mut io, &tls_cfg, &ent_tls)?;
    let (tls_data, tls_ctl) = attach_devtls(tcp_fd, &secrets)?;
    let _ = r::close(tcp_fd);

    let res = if let Some(name) = put_name {
        // Read stdin into buffer and PUT.
        let mut data = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match r::read(0, &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => data.extend_from_slice(&buf[..n]),
            }
        }
        let cmd = format!("PUT {name} {}\n", data.len());
        let _ = r::write(tls_data, cmd.as_bytes());
        let _ = r::write(tls_data, &data);
        let reply = read_line(tls_data)?;
        if reply.starts_with("OK") {
            Ok(())
        } else {
            Err("secstore: PUT rejected")
        }
    } else if let Some(name) = get_name {
        let cmd = format!("GET {name}\n");
        let _ = r::write(tls_data, cmd.as_bytes());
        let reply = read_line(tls_data)?;
        let Some(len_s) = reply.strip_prefix("OK ") else {
            return Err("secstore: GET failed");
        };
        let len: usize = len_s.trim().parse().map_err(|_| "bad GET len")?;
        let mut out = vec![0u8; len];
        let mut off = 0usize;
        while off < len {
            let n = r::read(tls_data, &mut out[off..]).map_err(|_| "read GET body failed")?;
            if n == 0 {
                break;
            }
            off += n;
        }
        let _ = r::write(1, &out[..off]);
        Ok(())
    } else {
        Err("secstore: specify -g or -P")
    };

    let _ = r::write(tls_ctl, b"alert 1 0");
    let _ = r::close(tls_data);
    let _ = r::close(tls_ctl);
    res
}

//! `auth/secstored`: Plan R encrypted secret vault server (`secstored(8)`).
//!
//! Listens on `tcp!*!5356` (default), runs `p9r1` X25519 PAKE authentication
//! with the client, wraps the connection in TLS 1.3 external-PSK via `#a/tls`,
//! and serves `GET <name>`, `PUT <name> <len>\n<data>`, and `LIST` over
//! AEAD-encrypted files in `-d dir`.
//!
//! Usage: `auth/secstored [-d dir] [-a addr] [-u user] [-p pass] [-D dom] [-1]`

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec;

use auth::{AuthIo, derive_user_key, keyfs_open, keyfs_seal, p9r1_direct_server};
use r::{Access, OpenFlags, OpenMode};
use sec::tls::{ServerConfig, TlsIo, TlsSecrets, encode_hex, server_handshake};

r::main!(run);

const RDWR: OpenMode = OpenMode {
    access: Access::ReadWrite,
    flags: OpenFlags::empty(),
};

struct FdWrap(r::Fd);

impl AuthIo for FdWrap {
    fn read_exact(&mut self, mut buf: &mut [u8]) -> Result<(), &'static str> {
        while !buf.is_empty() {
            let n = r::read(self.0, buf).map_err(|_| "secstored: read failed")?;
            if n == 0 {
                return Err("secstored: eof");
            }
            buf = &mut buf[n..];
        }
        Ok(())
    }

    fn write_all(&mut self, mut buf: &[u8]) -> Result<(), &'static str> {
        while !buf.is_empty() {
            let n = r::write(self.0, buf).map_err(|_| "secstored: write failed")?;
            if n == 0 {
                return Err("secstored: short write");
            }
            buf = &buf[n..];
        }
        Ok(())
    }
}

impl TlsIo for FdWrap {
    fn read_bytes(&mut self, buf: &mut [u8]) -> Result<usize, &'static str> {
        r::read(self.0, buf).map_err(|_| "secstored: tls read failed")
    }

    fn write_bytes(&mut self, buf: &[u8]) -> Result<usize, &'static str> {
        r::write(self.0, buf).map_err(|_| "secstored: tls write failed")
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
    let mut out = alloc::vec::Vec::new();
    let mut ch = [0u8; 1];
    while out.len() < 512 {
        let n = r::read(fd, &mut ch).map_err(|_| "read line failed")?;
        if n == 0 {
            break;
        }
        if ch[0] == b'\n' {
            break;
        }
        out.push(ch[0]);
    }
    String::from_utf8(out).map_err(|_| "non-utf8 command")
}

fn handle_client(tcp_fd: r::Fd, dir: &str, expect_user: &str, k_u: [u8; 32]) -> Result<(), &'static str> {
    let mut ent_auth = [0u8; 60];
    let mut ent_tls = [0u8; 64];
    r::getrandom(&mut ent_auth).map_err(|_| "no randomness: refusing to continue")?;
    r::getrandom(&mut ent_tls).map_err(|_| "no randomness: refusing to continue")?;

    let mut io = FdWrap(tcp_fd);
    let ai = p9r1_direct_server(&mut io, "secstore", &ent_auth, |_dom, u| {
        if u == expect_user {
            Ok(k_u)
        } else {
            Err("unknown secstore user")
        }
    })
    .inspect_err(|_| {
        // Slow down guessing: a failed attempt holds its connection a while.
        let _ = r::sleep(cmds::creds::AUTH_FAIL_DELAY_MS);
    })?;

    let tls_cfg = ServerConfig {
        cert_chain_der: alloc::vec::Vec::new(),
        signing_key: None,
        psk: Some((b"p9r1-secstore".to_vec(), ai.secret.to_vec())),
        alpn: alloc::vec::Vec::new(),
    };
    let secrets = server_handshake(&mut io, &tls_cfg, &ent_tls)?;
    let (tls_data, tls_ctl) = attach_devtls(tcp_fd, &secrets)?;
    let _ = r::close(tcp_fd);

    let line = read_line(tls_data)?;
    let parts: alloc::vec::Vec<&str> = line.split_ascii_whitespace().collect();
    match parts.as_slice() {
        ["PUT", name, len_s] => {
            if name.contains('/') || name.is_empty() {
                let _ = r::write(tls_data, b"ERR bad name\n");
            } else if let Ok(len) = len_s.parse::<usize>()
                && len <= 65536
            {
                let mut payload = vec![0u8; len];
                let mut off = 0usize;
                while off < len {
                    let Ok(n) = r::read(tls_data, &mut payload[off..]) else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    off += n;
                }
                let mut nonce = [0u8; 12];
                r::getrandom(&mut nonce).map_err(|_| "no randomness: refusing to continue")?;
                let sealed = keyfs_seal(&k_u, &nonce, &payload[..off]);
                let fpath = format!("{dir}/{name}");
                if let Ok(cp) = r::cstr(fpath.as_bytes())
                    && let Ok(fd) = r::create(
                        &cp,
                        OpenMode {
                            access: Access::Write,
                            flags: OpenFlags::TRUNC,
                        },
                        0o600,
                    )
                {
                    let _ = r::write(fd, &sealed);
                    let _ = r::close(fd);
                    let _ = r::write(tls_data, b"OK\n");
                } else {
                    let _ = r::write(tls_data, b"ERR store failed\n");
                }
            } else {
                let _ = r::write(tls_data, b"ERR bad length\n");
            }
        }
        ["GET", name] => {
            let fpath = format!("{dir}/{name}");
            if !name.contains('/')
                && let Ok(cp) = r::cstr(fpath.as_bytes())
                && let Ok(sealed) = r::read_all(&cp)
                && let Ok(pt) = keyfs_open(&k_u, &sealed)
            {
                let hdr = format!("OK {}\n", pt.len());
                let _ = r::write(tls_data, hdr.as_bytes());
                let _ = r::write(tls_data, &pt);
            } else {
                let _ = r::write(tls_data, b"ERR not found\n");
            }
        }
        _ => {
            let _ = r::write(tls_data, b"ERR unknown verb\n");
        }
    }

    let _ = r::write(tls_ctl, b"alert 1 0");
    let _ = r::close(tls_data);
    let _ = r::close(tls_ctl);
    Ok(())
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut opts = r::Opts::new(args.iter());
    let mut dir = String::from("/tmp/secstore");
    let mut addr = String::from("tcp!*!5356");
    let mut user = cmds::creds::default_user();
    let mut pass_arg: Option<String> = None;
    let mut dom = String::from("planr.local");
    let mut once = false;

    while let Some(opt) = opts.next() {
        match opt {
            'd' => {
                let v = opts
                    .arg()
                    .ok_or("usage: auth/secstored [-d dir] [-a addr] [-u user] [-p pass] [-D dom] [-1]")?;
                dir = String::from_utf8_lossy(v).into_owned();
            }
            'a' => {
                let v = opts
                    .arg()
                    .ok_or("usage: auth/secstored [-d dir] [-a addr] [-u user] [-p pass] [-D dom] [-1]")?;
                addr = String::from_utf8_lossy(v).into_owned();
            }
            'u' => {
                let v = opts
                    .arg()
                    .ok_or("usage: auth/secstored [-d dir] [-a addr] [-u user] [-p pass] [-D dom] [-1]")?;
                user = String::from_utf8_lossy(v).into_owned();
            }
            'p' => {
                let v = opts
                    .arg()
                    .ok_or("usage: auth/secstored [-d dir] [-a addr] [-u user] [-p pass] [-D dom] [-1]")?;
                pass_arg = Some(String::from_utf8_lossy(v).into_owned());
            }
            'D' => {
                let v = opts
                    .arg()
                    .ok_or("usage: auth/secstored [-d dir] [-a addr] [-u user] [-p pass] [-D dom] [-1]")?;
                dom = String::from_utf8_lossy(v).into_owned();
            }
            '1' => once = true,
            _ => return Err("usage: auth/secstored [-d dir] [-a addr] [-u user] [-p pass] [-D dom] [-1]"),
        }
    }

    let pass = cmds::creds::password(pass_arg.as_deref())?;
    let k_u = derive_user_key(pass.as_bytes(), &dom, &user);
    let listener = r::dial::announce(&addr).map_err(|_| "secstored: announce failed")?;
    loop {
        let conn = listener.accept().map_err(|_| "secstored: accept failed")?;
        let fd = conn.into_data();
        let res = handle_client(fd, &dir, &user, k_u);
        if once {
            return res;
        }
    }
}

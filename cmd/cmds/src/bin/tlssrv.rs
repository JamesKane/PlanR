//! `tlssrv`: Plan R TLS 1.3 server using `lib/sec::tls` and kernel `#a` (`devtls`).
//!
//! Usage:
//! - `tlssrv [-c cert.pem] [-k key.pem] [-p psk_hex] [-i psk_id] [-a addr] [-1] [-e] [cmd args...]`
//!   - `-a addr`: listen on `addr` (e.g. `tcp!*!8443`); without `-a`, wraps fd 0/1.
//!   - `-1`: accept a single connection and exit (useful for one-shot tests).
//!   - `-e`: echo server mode when no `cmd` is specified.
//!   - Without `-c`/`-k` (and without `-p`), generates a fresh self-signed Ed25519 cert.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::ffi::CString;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use r::{Access, OpenFlags, OpenMode, RforkFlags as F};
use sec::tls::{
    ServerConfig, ServerSigningKey, TlsIo, TlsSecrets, decode_hex, encode_hex, generate_self_signed_ed25519_cert,
    parse_pkcs8_private_key, server_handshake,
};
use sec::x509::pem_decode;

r::main!(run);

const RDWR: OpenMode = OpenMode {
    access: Access::ReadWrite,
    flags: OpenFlags::empty(),
};

struct FdIo {
    rfd: r::Fd,
    wfd: r::Fd,
}

impl TlsIo for FdIo {
    fn read_bytes(&mut self, buf: &mut [u8]) -> Result<usize, &'static str> {
        r::read(self.rfd, buf).map_err(|_| "tlssrv: read failed")
    }

    fn write_bytes(&mut self, buf: &[u8]) -> Result<usize, &'static str> {
        r::write(self.wfd, buf).map_err(|_| "tlssrv: write failed")
    }
}

fn attach_devtls(transport_fd: r::Fd, secrets: &TlsSecrets) -> Result<(r::Fd, r::Fd), &'static str> {
    let ctl = r::open(c"#a/tls/clone", RDWR).map_err(|_| "open #a/tls/clone failed")?;
    let mut buf = [0u8; 32];
    let n = r::read(ctl, &mut buf).map_err(|_| "read #a/tls/clone failed")?;
    let conv = core::str::from_utf8(&buf[..n]).unwrap_or("0").trim().to_string();

    let fd_cmd = format!("fd {transport_fd} 0x0304");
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
        return Err("devtls ctl setup failed");
    }

    let data_path = format!("#a/tls/{conv}/data");
    let cdata = r::cstr(data_path.as_bytes()).map_err(|_| "bad devtls data path")?;
    let Ok(data) = r::open(&cdata, RDWR) else {
        let _ = r::close(ctl);
        return Err("open #a/tls data failed");
    };
    Ok((data, ctl))
}

fn handle_conn(tcp_fd: r::Fd, cfg: &ServerConfig, cmd: &[String], echo_mode: bool) -> Result<(), &'static str> {
    let mut entropy = [0u8; 64];
    r::getrandom(&mut entropy).map_err(|_| "no randomness: refusing to continue")?;
    let mut io = FdIo {
        rfd: tcp_fd,
        wfd: tcp_fd,
    };
    let secrets = server_handshake(&mut io, cfg, &entropy)?;
    let (tls_data, tls_ctl) = attach_devtls(tcp_fd, &secrets)?;
    let _ = r::close(tcp_fd);

    if !cmd.is_empty() {
        let _ = r::dup(tls_data, Some(0));
        let _ = r::dup(tls_data, Some(1));
        let _ = r::close(tls_data);
        let _ = r::close(tls_ctl);
        let cargs: Vec<CString> = cmd.iter().filter_map(|s| r::cstr(s.as_bytes()).ok()).collect();
        let refs: Vec<&core::ffi::CStr> = cargs.iter().map(CString::as_c_str).collect();
        let err = r::exec_path(cmd[0].as_bytes(), &refs);
        r::eprintln!("tlssrv: exec failed: {}", r::Text(err.as_bytes()));
        return Err("exec failed");
    }

    if echo_mode {
        let mut buf = [0u8; 4096];
        loop {
            match r::read(tls_data, &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if r::write(tls_data, &buf[..n]).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = r::write(tls_ctl, b"alert 1 0");
    }
    let _ = r::close(tls_data);
    let _ = r::close(tls_ctl);
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn run(args: r::Args) -> Result<(), &'static str> {
    let mut opts = r::Opts::new(args.iter());
    let mut cert_path: Option<String> = None;
    let mut key_path: Option<String> = None;
    let mut psk_hex: Option<String> = None;
    let mut psk_id = String::from("p9r1");
    let mut addr: Option<String> = None;
    let mut cn = String::from("localhost");
    let mut once = false;
    let mut echo_mode = false;

    while let Some(opt) = opts.next() {
        match opt {
            'c' => {
                let v = opts
                    .arg()
                    .ok_or("usage: tlssrv [-c cert] [-k key] [-p psk] [-a addr] [-1] [-e] [cmd ...]")?;
                cert_path = Some(String::from_utf8_lossy(v).into_owned());
            }
            'k' => {
                let v = opts
                    .arg()
                    .ok_or("usage: tlssrv [-c cert] [-k key] [-p psk] [-a addr] [-1] [-e] [cmd ...]")?;
                key_path = Some(String::from_utf8_lossy(v).into_owned());
            }
            'p' => {
                let v = opts
                    .arg()
                    .ok_or("usage: tlssrv [-c cert] [-k key] [-p psk] [-a addr] [-1] [-e] [cmd ...]")?;
                psk_hex = Some(String::from_utf8_lossy(v).into_owned());
            }
            'i' => {
                let v = opts.arg().ok_or("usage: tlssrv [-i psk_id]")?;
                psk_id = String::from_utf8_lossy(v).into_owned();
            }
            'a' => {
                let v = opts.arg().ok_or("usage: tlssrv [-a addr]")?;
                addr = Some(String::from_utf8_lossy(v).into_owned());
            }
            'n' => {
                let v = opts.arg().ok_or("usage: tlssrv [-n cn]")?;
                cn = String::from_utf8_lossy(v).into_owned();
            }
            '1' => once = true,
            'e' => echo_mode = true,
            _ => return Err("usage: tlssrv [-c cert] [-k key] [-p psk] [-i id] [-a addr] [-n cn] [-1] [-e] [cmd ...]"),
        }
    }

    let cmd: Vec<String> = opts
        .rest()
        .into_iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();

    let psk = if let Some(hex) = &psk_hex {
        let bytes = decode_hex(hex).ok_or("bad hex -p psk")?;
        Some((psk_id.into_bytes(), bytes))
    } else {
        None
    };

    let (cert_chain_der, signing_key) = if let (Some(cp), Some(kp)) = (&cert_path, &key_path) {
        let cc = r::cstr(cp.as_bytes()).map_err(|_| "bad cert path")?;
        let ck = r::cstr(kp.as_bytes()).map_err(|_| "bad key path")?;
        let cert_pem = r::read_all(&cc).map_err(|_| "cannot read cert")?;
        let key_pem = r::read_all(&ck).map_err(|_| "cannot read key")?;
        let certs: Vec<Vec<u8>> = pem_decode(&cert_pem)
            .into_iter()
            .filter(|(l, _)| l == "CERTIFICATE")
            .map(|(_, d)| d)
            .collect();
        let key = pem_decode(&key_pem)
            .into_iter()
            .find_map(|(_, d)| parse_pkcs8_private_key(&d))
            .ok_or("cannot parse private key")?;
        (certs, Some(key))
    } else if psk.is_some() {
        (Vec::new(), None)
    } else {
        let mut seed = [0u8; 32];
        r::getrandom(&mut seed).map_err(|_| "no randomness: refusing to continue")?;
        let cert = generate_self_signed_ed25519_cert(&cn, &seed);
        (alloc::vec![cert], Some(ServerSigningKey::Ed25519(seed)))
    };

    let cfg = ServerConfig {
        cert_chain_der,
        signing_key,
        psk,
        alpn: Vec::new(),
    };

    if let Some(listen_addr) = addr {
        let listener = r::dial::announce(&listen_addr).map_err(|_| "tlssrv: announce failed")?;
        loop {
            let conn = listener.accept().map_err(|_| "tlssrv: accept failed")?;
            let fd = conn.into_data();
            if once {
                return handle_conn(fd, &cfg, &cmd, echo_mode);
            }
            match r::rfork(F::PROC | F::FDG | F::NOWAIT) {
                Ok(0) => {
                    drop(listener);
                    let res = handle_conn(fd, &cfg, &cmd, echo_mode);
                    r::exits(res.err().map(str::as_bytes))
                }
                Ok(_) | Err(_) => {
                    let _ = r::close(fd);
                }
            }
        }
    }
    // Wrap stdin/stdout (fd 0) directly when invoked by `listen`.
    handle_conn(0, &cfg, &cmd, echo_mode)
}

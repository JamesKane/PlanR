//! `tlsclient`: Plan R TLS 1.3 client using `lib/sec::tls` and kernel `#a` (`devtls`).
//!
//! Usage: `tlsclient [-s sni] [-c ca.pem] [-p psk_hex] [-i psk_id] [-a alpn] addr [cmd args...]`

#![no_std]
#![no_main]

extern crate alloc;

use alloc::ffi::CString;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use r::{Access, OpenFlags, OpenMode};
use sec::tls::{ClientConfig, TlsIo, TlsSecrets, client_handshake, decode_hex, encode_hex};
use sec::x509::{Certificate, pem_decode};

r::main!(run);

const RDWR: OpenMode = OpenMode {
    access: Access::ReadWrite,
    flags: OpenFlags::empty(),
};

struct FdIo(r::Fd);

impl TlsIo for FdIo {
    fn read_bytes(&mut self, buf: &mut [u8]) -> Result<usize, &'static str> {
        r::read(self.0, buf).map_err(|_| "tlsclient: read failed")
    }

    fn write_bytes(&mut self, buf: &[u8]) -> Result<usize, &'static str> {
        r::write(self.0, buf).map_err(|_| "tlsclient: write failed")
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

#[allow(clippy::too_many_lines)]
fn run(args: r::Args) -> Result<(), &'static str> {
    let mut opts = r::Opts::new(args.iter());
    let mut sni: Option<String> = None;
    let mut ca_path: Option<String> = None;
    let mut psk_hex: Option<String> = None;
    let mut psk_id = String::from("p9r1");
    let mut alpn: Vec<Vec<u8>> = Vec::new();

    while let Some(opt) = opts.next() {
        match opt {
            's' => {
                let v = opts
                    .arg()
                    .ok_or("usage: tlsclient [-s sni] [-c ca] [-p psk] [-i id] addr [cmd ...]")?;
                sni = Some(String::from_utf8_lossy(v).into_owned());
            }
            'c' => {
                let v = opts
                    .arg()
                    .ok_or("usage: tlsclient [-s sni] [-c ca] [-p psk] [-i id] addr [cmd ...]")?;
                ca_path = Some(String::from_utf8_lossy(v).into_owned());
            }
            'p' => {
                let v = opts
                    .arg()
                    .ok_or("usage: tlsclient [-s sni] [-c ca] [-p psk] [-i id] addr [cmd ...]")?;
                psk_hex = Some(String::from_utf8_lossy(v).into_owned());
            }
            'i' => {
                let v = opts
                    .arg()
                    .ok_or("usage: tlsclient [-s sni] [-c ca] [-p psk] [-i id] addr [cmd ...]")?;
                psk_id = String::from_utf8_lossy(v).into_owned();
            }
            'a' => {
                let v = opts.arg().ok_or("usage: tlsclient [-a alpn] addr [cmd ...]")?;
                alpn.push(v.to_vec());
            }
            _ => return Err("usage: tlsclient [-s sni] [-c ca] [-p psk] [-i id] [-a alpn] addr [cmd ...]"),
        }
    }

    let rest: Vec<String> = opts
        .rest()
        .into_iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();
    let Some(addr) = rest.first() else {
        r::eprintln!("usage: tlsclient [-s sni] [-c ca] [-p psk] [-i id] addr [cmd ...]");
        return Err("usage");
    };

    let mut trust_anchors = Vec::new();
    let mut verify_cert = false;
    if let Some(cp) = &ca_path {
        let cpath = r::cstr(cp.as_bytes()).map_err(|_| "bad ca path")?;
        let pem = r::read_all(&cpath).map_err(|_| "cannot read ca file")?;
        for (label, der) in pem_decode(&pem) {
            if label == "CERTIFICATE"
                && let Ok(cert) = Certificate::parse_der(&der)
            {
                trust_anchors.push(cert);
            }
        }
        verify_cert = true;
    }

    let psk = if let Some(hex) = &psk_hex {
        let bytes = decode_hex(hex).ok_or("bad hex -p psk")?;
        Some((psk_id.into_bytes(), bytes))
    } else {
        None
    };

    let dial_addr = r::dial::netmkaddr(addr, Some("tcp"), Some("https"));
    let conn = r::dial::dial(&dial_addr, None).map_err(|_| "tlsclient: dial failed")?;
    let tcp_fd = conn.into_data();

    let mut entropy = [0u8; 96];
    let _ = r::getrandom(&mut entropy);
    let cfg = ClientConfig {
        server_name: sni,
        alpn,
        psk,
        trust_anchors,
        verify_cert,
    };
    let mut io = FdIo(tcp_fd);
    let secrets = match client_handshake(&mut io, &cfg, &entropy) {
        Ok(s) => s,
        Err(e) => {
            let _ = r::close(tcp_fd);
            r::eprintln!("tlsclient: handshake failed: {e}");
            return Err(e);
        }
    };

    let (tls_data, tls_ctl) = match attach_devtls(tcp_fd, &secrets) {
        Ok(fds) => fds,
        Err(e) => {
            let _ = r::close(tcp_fd);
            return Err(e);
        }
    };
    // devtls holds a reference to tcp_fd's kernel Chan now.
    let _ = r::close(tcp_fd);

    if rest.len() > 1 {
        let _ = r::dup(tls_data, Some(0));
        let _ = r::dup(tls_data, Some(1));
        let _ = r::close(tls_data);
        let _ = r::close(tls_ctl);
        let cmd_args: Vec<CString> = rest[1..].iter().filter_map(|s| r::cstr(s.as_bytes()).ok()).collect();
        let refs: Vec<&core::ffi::CStr> = cmd_args.iter().map(CString::as_c_str).collect();
        let err = r::exec_path(rest[1].as_bytes(), &refs);
        r::eprintln!("tlsclient: exec failed: {}", r::Text(err.as_bytes()));
        return Err("exec failed");
    }

    // Interactive/pipe bridge: stdin -> tls_data and tls_data -> stdout.
    let tx_thread = r::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match r::read(0, &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if r::write(tls_data, &buf[..n]).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = r::write(tls_ctl, b"alert 1 0");
    })
    .map_err(|_| "tlsclient: spawn failed")?;

    let mut rx_buf = [0u8; 4096];
    loop {
        match r::read(tls_data, &mut rx_buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let _ = r::write(1, &rx_buf[..n]);
            }
        }
    }
    tx_thread.join();
    let _ = r::close(tls_data);
    let _ = r::close(tls_ctl);
    Ok(())
}

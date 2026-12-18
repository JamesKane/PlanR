//! `hget`: minimal HTTP/1.1 & HTTPS (TLS 1.3 over `#a/tls`) client.
//!
//! Usage: `hget [-o outfile] [-c ca.pem] url`

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use r::{Access, OpenFlags, OpenMode};
use sec::tls::{ClientConfig, TlsIo, TlsSecrets, client_handshake, encode_hex};
use sec::x509::{Certificate, pem_decode};

r::main!(run);

const RDWR: OpenMode = OpenMode {
    access: Access::ReadWrite,
    flags: OpenFlags::empty(),
};

struct FdIo(r::Fd);

impl TlsIo for FdIo {
    fn read_bytes(&mut self, buf: &mut [u8]) -> Result<usize, &'static str> {
        r::read(self.0, buf).map_err(|_| "hget: read failed")
    }

    fn write_bytes(&mut self, buf: &[u8]) -> Result<usize, &'static str> {
        r::write(self.0, buf).map_err(|_| "hget: write failed")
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

struct ParsedUrl {
    https: bool,
    host: String,
    port: u16,
    path: String,
}

fn parse_url(url: &str) -> Result<ParsedUrl, &'static str> {
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err("hget: url must start with http:// or https://");
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let default_port = if https { 443 } else { 80 };
    let (host, port) = if let Some(b) = authority.strip_prefix('[') {
        // IPv6 literal [::1]:port
        let (h, tail) = b.split_once(']').ok_or("hget: bad ipv6 url")?;
        let p = if let Some(ps) = tail.strip_prefix(':') {
            ps.parse::<u16>().map_err(|_| "hget: bad port")?
        } else {
            default_port
        };
        (h.to_string(), p)
    } else if let Some((h, ps)) = authority.rsplit_once(':') {
        let p = ps.parse::<u16>().map_err(|_| "hget: bad port")?;
        (h.to_string(), p)
    } else {
        (authority.to_string(), default_port)
    };
    Ok(ParsedUrl {
        https,
        host,
        port,
        path: path.to_string(),
    })
}

fn decode_chunked(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(pos) = data.windows(2).position(|w| w == b"\r\n") {
        let size_s = core::str::from_utf8(&data[..pos])
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let Ok(sz) = usize::from_str_radix(size_s, 16) else {
            break;
        };
        data = &data[pos + 2..];
        if sz == 0 || sz > data.len() {
            break;
        }
        out.extend_from_slice(&data[..sz]);
        data = &data[sz..];
        if data.starts_with(b"\r\n") {
            data = &data[2..];
        }
    }
    out
}

fn fetch_once(
    url: &str,
    trust_anchors: &[Certificate],
    verify_cert: bool,
) -> Result<(u16, Option<String>, Vec<u8>), &'static str> {
    let u = parse_url(url)?;
    let dial_addr = format!("tcp!{}!{}", u.host, u.port);
    let conn = r::dial::dial(&dial_addr, None).map_err(|_| "hget: dial failed")?;
    let tcp_fd = conn.into_data();

    let (io_fd, tls_ctl) = if u.https {
        let mut entropy = [0u8; 96];
        let _ = r::getrandom(&mut entropy);
        let cfg = ClientConfig {
            server_name: Some(u.host.clone()),
            alpn: alloc::vec![b"http/1.1".to_vec()],
            psk: None,
            trust_anchors: trust_anchors.to_vec(),
            verify_cert,
        };
        let mut io = FdIo(tcp_fd);
        let secrets = match client_handshake(&mut io, &cfg, &entropy) {
            Ok(s) => s,
            Err(e) => {
                let _ = r::close(tcp_fd);
                return Err(e);
            }
        };
        let (data, ctl) = match attach_devtls(tcp_fd, &secrets) {
            Ok(p) => p,
            Err(e) => {
                let _ = r::close(tcp_fd);
                return Err(e);
            }
        };
        let _ = r::close(tcp_fd);
        (data, Some(ctl))
    } else {
        (tcp_fd, None)
    };

    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: planr-hget/1.0\r\nConnection: close\r\n\r\n",
        u.path, u.host
    );
    let mut off = 0usize;
    let req_bytes = req.as_bytes();
    while off < req_bytes.len() {
        let Ok(n) = r::write(io_fd, &req_bytes[off..]) else {
            let _ = r::close(io_fd);
            if let Some(c) = tls_ctl {
                let _ = r::close(c);
            }
            return Err("hget: write request failed");
        };
        if n == 0 {
            break;
        }
        off += n;
    }

    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match r::read(io_fd, &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
        }
    }
    let _ = r::close(io_fd);
    if let Some(c) = tls_ctl {
        let _ = r::close(c);
    }

    let hdr_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("hget: malformed http response")?;
    let hdr_str = core::str::from_utf8(&raw[..hdr_end]).map_err(|_| "hget: non-utf8 headers")?;
    let body_raw = &raw[hdr_end + 4..];

    let mut lines = hdr_str.split("\r\n");
    let status_line = lines.next().ok_or("hget: missing status line")?;
    let status: u16 = status_line
        .split_ascii_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or("hget: bad status code")?;

    let mut location = None;
    let mut chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("location") {
                location = Some(v.trim().to_string());
            } else if k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        }
    }
    let body = if chunked {
        decode_chunked(body_raw)
    } else {
        body_raw.to_vec()
    };
    Ok((status, location, body))
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut opts = r::Opts::new(args.iter());
    let mut out_path: Option<String> = None;
    let mut ca_path: Option<String> = None;

    while let Some(opt) = opts.next() {
        match opt {
            'o' => {
                let v = opts.arg().ok_or("usage: hget [-o file] [-c ca.pem] url")?;
                out_path = Some(String::from_utf8_lossy(v).into_owned());
            }
            'c' => {
                let v = opts.arg().ok_or("usage: hget [-o file] [-c ca.pem] url")?;
                ca_path = Some(String::from_utf8_lossy(v).into_owned());
            }
            _ => return Err("usage: hget [-o file] [-c ca.pem] url"),
        }
    }
    let rest: Vec<String> = opts
        .rest()
        .into_iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();
    let Some(mut url) = rest.first().cloned() else {
        r::eprintln!("usage: hget [-o file] [-c ca.pem] url");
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

    let mut body = Vec::new();
    for _ in 0..5 {
        let (status, loc, data) = fetch_once(&url, &trust_anchors, verify_cert)?;
        if matches!(status, 301 | 302 | 303 | 307 | 308)
            && let Some(next_url) = loc
        {
            url = next_url;
            continue;
        }
        if !(200..300).contains(&status) {
            r::eprintln!("hget: HTTP status {status}");
            return Err("hget: non-2xx status");
        }
        body = data;
        break;
    }

    let fd = if let Some(p) = out_path {
        let cp = r::cstr(p.as_bytes()).map_err(|_| "bad output path")?;
        r::create(
            &cp,
            OpenMode {
                access: Access::Write,
                flags: OpenFlags::TRUNC,
            },
            0o644,
        )
        .map_err(|_| "hget: create output file failed")?
    } else {
        1
    };

    let mut off = 0usize;
    while off < body.len() {
        let n = r::write(fd, &body[off..]).map_err(|_| "hget: write output failed")?;
        if n == 0 {
            break;
        }
        off += n;
    }
    if fd != 1 {
        let _ = r::close(fd);
    }
    Ok(())
}

//! `auth/authsrv`: Plan R `p9r1` ticket-granting authentication server (ADR 0012).
//!
//! Listens on `tcp!*!567` (default), reads `TicketReq` frames, loads client
//! and server `K_u` secrets from `/mnt/keys/<user>/key` (served by `auth/keyfs`),
//! and issues `ChaCha20-Poly1305` AEAD `(T_c, T_s)` ticket pairs bound to the
//! client's ephemeral X25519 PAKE key.
//!
//! Usage: `auth/authsrv [-k keysdir] [-a addr] [-1]`

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec;

use auth::{TicketReq, authsrv_issue_tickets};

r::main!(run);

fn read_exact(fd: r::Fd, mut buf: &mut [u8]) -> Result<(), &'static str> {
    while !buf.is_empty() {
        let n = r::read(fd, buf).map_err(|_| "authsrv: read failed")?;
        if n == 0 {
            return Err("authsrv: eof");
        }
        buf = &mut buf[n..];
    }
    Ok(())
}

fn write_all(fd: r::Fd, mut buf: &[u8]) -> Result<(), &'static str> {
    while !buf.is_empty() {
        let n = r::write(fd, buf).map_err(|_| "authsrv: write failed")?;
        if n == 0 {
            return Err("authsrv: short write");
        }
        buf = &buf[n..];
    }
    Ok(())
}

fn load_key(keysdir: &str, user: &str) -> Result<[u8; 32], &'static str> {
    let st_path = format!("{keysdir}/{user}/status");
    let cst = r::cstr(st_path.as_bytes()).map_err(|_| "bad user")?;
    let st = r::read_all(&cst).map_err(|_| "authsrv: unknown user")?;
    if !st.starts_with(b"ok") {
        return Err("authsrv: user disabled");
    }
    let k_path = format!("{keysdir}/{user}/key");
    let ck = r::cstr(k_path.as_bytes()).map_err(|_| "bad key path")?;
    let bytes = r::read_all(&ck).map_err(|_| "authsrv: cannot read key")?;
    bytes.try_into().map_err(|_| "authsrv: bad key length")
}

fn handle_request(fd: r::Fd, keysdir: &str) -> Result<(), &'static str> {
    let mut len_b = [0u8; 2];
    read_exact(fd, &mut len_b)?;
    let len = usize::from(u16::from_be_bytes(len_b));
    if len == 0 || len > 4096 {
        return Err("authsrv: bad request length");
    }
    let mut req_buf = vec![0u8; len];
    read_exact(fd, &mut req_buf)?;
    let req = TicketReq::decode(&req_buf)?;

    let k_client = load_key(keysdir, &req.uid)?;
    let k_server = load_key(keysdir, &req.hostid)?;
    let mut entropy = [0u8; 88];
    r::getrandom(&mut entropy).map_err(|_| "no randomness: refusing to continue")?;
    let (reply, _ks) = authsrv_issue_tickets(&req, &k_client, &k_server, &entropy)?;
    let wire = reply.encode()?;
    let wlen = u16::try_from(wire.len()).map_err(|_| "authsrv: reply too large")?;
    write_all(fd, &wlen.to_be_bytes())?;
    write_all(fd, &wire)?;
    Ok(())
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut opts = r::Opts::new(args.iter());
    let mut keysdir = String::from("/mnt/keys");
    let mut addr = String::from("tcp!*!567");
    let mut once = false;

    while let Some(opt) = opts.next() {
        match opt {
            'k' => {
                let v = opts.arg().ok_or("usage: auth/authsrv [-k keysdir] [-a addr] [-1]")?;
                keysdir = String::from_utf8_lossy(v).into_owned();
            }
            'a' => {
                let v = opts.arg().ok_or("usage: auth/authsrv [-k keysdir] [-a addr] [-1]")?;
                addr = String::from_utf8_lossy(v).into_owned();
            }
            '1' => once = true,
            _ => return Err("usage: auth/authsrv [-k keysdir] [-a addr] [-1]"),
        }
    }

    let listener = r::dial::announce(&addr).map_err(|_| "authsrv: announce failed")?;
    loop {
        let conn = listener.accept().map_err(|_| "authsrv: accept failed")?;
        let fd = conn.into_data();
        let res = handle_request(fd, &keysdir);
        let _ = r::close(fd);
        if once {
            return res;
        }
    }
}

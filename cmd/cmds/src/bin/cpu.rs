//! `cpu`: Plan R remote CPU connection client and server (`cpu(1)`).
//!
//! Authenticates with ADR 0012 `p9r1` X25519 PAKE, upgrades to TLS 1.3
//! external-PSK via kernel `#a/tls`, exports the caller's namespace over the
//! encrypted session so the remote server mounts it at `/mnt/term`, switches
//! identity via `#¤/capuse`, and runs `/bin/rc` (or `-c cmd`).
//!
//! Compatible with Plan R's host-zone `tools/rterm` client.
//!
//! Usage:
//! - Server: `cpu -R [-a addr] [-u user] [-p pass] [-D dom] [-1]`
//! - Client: `cpu -h host [-u user] [-p pass] [-D dom] [-e root] [-c cmd]`

#![no_std]
#![no_main]

extern crate alloc;

use alloc::ffi::CString;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use auth::{
    derive_user_key, make_capability, p9r1_direct_client, p9r1_direct_server,
    rcpu::{self, CHAN_9P_C2S, CHAN_9P_S2C, CHAN_EXIT, CHAN_STDIN, CHAN_STDOUT},
};
use cmds::devtls::{self, FdIo};
use cmds::localfs::LocalFs;
use ninep::srv::Srv;
use r::thread::{Mutex, spawn};
use r::{Access, BindFlags, OpenFlags, OpenMode, RforkFlags as F};
use sec::tls::{ClientConfig, ServerConfig, client_handshake, server_handshake};

r::main!(run);

fn write_all(fd: r::Fd, mut buf: &[u8]) -> Result<(), &'static str> {
    while !buf.is_empty() {
        let n = r::write(fd, buf).map_err(|_| "cpu: write failed")?;
        if n == 0 {
            return Err("cpu: short write");
        }
        buf = &buf[n..];
    }
    Ok(())
}

fn read_exact(fd: r::Fd, mut buf: &mut [u8]) -> Result<(), &'static str> {
    while !buf.is_empty() {
        let n = r::read(fd, buf).map_err(|_| "cpu: read failed")?;
        if n == 0 {
            return Err("cpu: eof");
        }
        buf = &mut buf[n..];
    }
    Ok(())
}

fn read_line(fd: r::Fd) -> Result<String, &'static str> {
    let mut out = Vec::new();
    let mut b = [0u8; 1];
    while out.len() < 1024 {
        let n = r::read(fd, &mut b).map_err(|_| "cpu: read line failed")?;
        if n == 0 || b[0] == b'\n' {
            break;
        }
        out.push(b[0]);
    }
    String::from_utf8(out).map_err(|_| "cpu: non-utf8 header")
}

/// Becomes `target_user` through the capability device, and checks that it
/// worked. Any failure is an error: the caller must not run the session, or
/// the remote shell would run as whoever started the server.
fn chuid(target_user: &str) -> Result<(), &'static str> {
    if target_user.is_empty() {
        return Err("cpu: no authenticated user to switch to");
    }
    let cur_b = r::read_all(c"/dev/user").map_err(|_| "cpu: cannot read /dev/user")?;
    let cur = core::str::from_utf8(&cur_b).map_err(|_| "cpu: bad /dev/user")?.trim();
    if cur == target_user {
        return Ok(());
    }
    let mut rand = [0u8; 24];
    r::getrandom(&mut rand).map_err(|_| "cpu: no randomness for the capability")?;
    let (hash, cap) = make_capability(cur, target_user, &rand);
    let wmode = OpenMode {
        access: Access::Write,
        flags: OpenFlags::empty(),
    };
    let hfd = r::open(c"#¤/caphash", wmode).map_err(|_| "cpu: cannot open caphash")?;
    let ok = r::write(hfd, &hash).is_ok();
    let _ = r::close(hfd);
    if !ok {
        return Err("cpu: caphash write failed");
    }
    let ufd = r::open(c"#¤/capuse", wmode).map_err(|_| "cpu: cannot open capuse")?;
    let used = r::write(ufd, cap.as_bytes()).is_ok();
    let _ = r::close(ufd);
    if !used {
        return Err("cpu: capuse refused the capability");
    }
    let now_b = r::read_all(c"/dev/user").map_err(|_| "cpu: cannot re-read /dev/user")?;
    if core::str::from_utf8(&now_b).map(str::trim) != Ok(target_user) {
        return Err("cpu: identity switch did not take effect");
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn handle_server_conn(tcp_fd: r::Fd, expect_user: &str, k_u: [u8; 32]) -> Result<(), &'static str> {
    let mut ent_auth = [0u8; 60];
    let mut ent_tls = [0u8; 64];
    r::getrandom(&mut ent_auth).map_err(|_| "no randomness: refusing to continue")?;
    r::getrandom(&mut ent_tls).map_err(|_| "no randomness: refusing to continue")?;

    let mut io = FdIo(tcp_fd);
    let ai = p9r1_direct_server(&mut io, "rcpu", &ent_auth, |_dom, u| {
        if !expect_user.is_empty() && u == expect_user {
            Ok(k_u)
        } else {
            Err("cpu: unauthorized user")
        }
    })
    .inspect_err(|_| {
        // Slow down guessing: a failed attempt holds its connection a while.
        let _ = r::sleep(cmds::creds::AUTH_FAIL_DELAY_MS);
    })?;

    let tls_cfg = ServerConfig {
        cert_chain_der: Vec::new(),
        signing_key: None,
        psk: Some((b"p9r1-rcpu".to_vec(), ai.secret.to_vec())),
        alpn: Vec::new(),
    };
    let secrets = server_handshake(&mut io, &tls_cfg, &ent_tls)?;
    let (tls_data, tls_ctl) = devtls::attach(tcp_fd, &secrets)?;
    if tcp_fd > 2 {
        let _ = r::close(tcp_fd);
    }

    // Read session line: "RCPU1 <0|1> [cmd...]"
    let header = read_line(tls_data)?;
    let Some(rest) = header.strip_prefix("RCPU1 ") else {
        let _ = r::close(tls_data);
        let _ = r::close(tls_ctl);
        return Err("cpu: bad RCPU1 header");
    };
    let (export_s, cmd_str) = rest.split_once(' ').unwrap_or((rest, ""));
    let want_export = export_s.trim() == "1";
    let cmd_str = cmd_str.trim().to_string();
    write_all(tls_data, b"OK\n")?;

    let [in_r, in_w] = r::pipe().map_err(|_| "cpu: pipe in failed")?;
    let [out_r, out_w] = r::pipe().map_err(|_| "cpu: pipe out failed")?;
    let [mnt_c, mnt_s] = r::pipe().map_err(|_| "cpu: pipe mnt failed")?;

    // Fork the remote shell/command BEFORE spawning any RFMEM threads so the
    // child never inherits a locked user-space heap or mutex across CoW rfork.
    // The child's `mount(mnt_c, ...)` queues its 9P `Tversion` into the kernel
    // pipe buffer and sleeps until `_p9_thread` / `_rx_thread` start below.
    let child_pid = match r::rfork(F::PROC | F::FDG | F::NAMEG | F::NOTEG) {
        Err(_) => return Err("cpu: rfork child failed"),
        Ok(0) => {
            let _ = r::close(in_w);
            let _ = r::close(out_r);
            let _ = r::close(mnt_s);
            let _ = r::close(tls_data);
            let _ = r::close(tls_ctl);

            if want_export {
                let _ = r::mount(mnt_c, None, c"/mnt/term", BindFlags::empty(), c"");
            }
            let _ = r::close(mnt_c);

            if let Err(e) = chuid(&ai.cuid) {
                r::eprintln!("{e}");
                r::exits(Some(e.as_bytes()));
            }

            let _ = r::dup(in_r, Some(0));
            let _ = r::dup(out_w, Some(1));
            let _ = r::dup(out_w, Some(2));
            let _ = r::close(in_r);
            let _ = r::close(out_w);

            if cmd_str.is_empty() {
                let err = r::exec(c"/bin/rc", &[c"rc"]);
                r::exits(Some(err.as_bytes()))
            }
            let ccmd = CString::new(cmd_str).unwrap_or_default();
            let err = r::exec(c"/bin/rc", &[c"rc", c"-c", ccmd.as_c_str()]);
            r::exits(Some(err.as_bytes()))
        }
        Ok(pid) => {
            let _ = r::close(in_r);
            let _ = r::close(out_w);
            let _ = r::close(mnt_c);
            pid
        }
    };

    let tx_lock = Arc::new(Mutex::new(()));

    // Pump 9P Tmsg requests from `mnt_s` -> CHAN_9P_C2S on `tls_data`.
    let tx_9p = Arc::clone(&tx_lock);
    let _p9_thread = if want_export {
        Some(
            spawn(move || {
                let mut len_b = [0u8; 4];
                loop {
                    if read_exact(mnt_s, &mut len_b).is_err() {
                        break;
                    }
                    let total = usize::try_from(u32::from_le_bytes(len_b)).unwrap_or(0);
                    if !(4..=65_536).contains(&total) {
                        break;
                    }
                    let mut msg = vec![0u8; total];
                    msg[0..4].copy_from_slice(&len_b);
                    if read_exact(mnt_s, &mut msg[4..]).is_err() {
                        break;
                    }
                    let _g = tx_9p.lock();
                    if rcpu::write_frame(&mut FdIo(tls_data), CHAN_9P_C2S, &msg).is_err() {
                        break;
                    }
                }
            })
            .map_err(|_| "cpu: spawn 9p pump failed")?,
        )
    } else {
        None
    };

    // Pump incoming frames from `tls_data` -> `in_w` (stdin) and `mnt_s` (9P Rmsg).
    let in_w_closed = Arc::new(Mutex::new(false));
    let in_w_flag = Arc::clone(&in_w_closed);
    let _rx_thread = spawn(move || {
        let mut reader = FdIo(tls_data);
        while let Ok((chan, payload)) = rcpu::read_frame(&mut reader) {
            match chan {
                CHAN_STDIN => {
                    if payload.is_empty() {
                        let mut c = in_w_flag.lock();
                        if !*c {
                            *c = true;
                            let _ = r::close(in_w);
                        }
                    } else {
                        let _ = write_all(in_w, &payload);
                    }
                }
                CHAN_9P_S2C if want_export => {
                    let _ = write_all(mnt_s, &payload);
                }
                _ => {}
            }
        }
        let mut c = in_w_flag.lock();
        if !*c {
            *c = true;
            let _ = r::close(in_w);
        }
    })
    .map_err(|_| "cpu: spawn rx failed")?;

    // Pump child stdout/stderr from `out_r` -> CHAN_STDOUT on `tls_data`.
    let tx_out = Arc::clone(&tx_lock);
    let stdout_thread = spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match r::read(out_r, &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let _g = tx_out.lock();
                    if rcpu::write_frame(&mut FdIo(tls_data), CHAN_STDOUT, &buf[..n]).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = r::close(out_r);
    })
    .map_err(|_| "cpu: spawn stdout failed")?;

    // Wait for child, drain stdout, send CHAN_EXIT, and close TLS cleanly.
    let exit_status = loop {
        match r::wait() {
            Ok(w) if w.pid == child_pid => break w.status().to_vec(),
            Ok(_) => {}
            Err(_) => break Vec::new(),
        }
    };
    stdout_thread.join();
    {
        let _g = tx_lock.lock();
        let _ = rcpu::write_frame(&mut FdIo(tls_data), CHAN_EXIT, &exit_status);
        let _ = r::write(tls_ctl, b"alert 1 0");
    }
    let _ = r::close(mnt_s);
    let _ = r::close(tls_data);
    let _ = r::close(tls_ctl);
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn run_client(host: &str, user: &str, pass: &str, dom: &str, export_root: &str, cmd: &str) -> Result<(), &'static str> {
    let dial_addr = r::dial::netmkaddr(host, Some("tcp"), Some("rcpu"));
    let conn = r::dial::dial(&dial_addr, None).map_err(|_| "cpu: dial failed")?;
    let tcp_fd = conn.into_data();

    let k_u = derive_user_key(pass.as_bytes(), dom, user);
    let mut ent_auth = [0u8; 60];
    let mut ent_tls = [0u8; 96];
    r::getrandom(&mut ent_auth).map_err(|_| "no randomness: refusing to continue")?;
    r::getrandom(&mut ent_tls).map_err(|_| "no randomness: refusing to continue")?;

    let mut io = FdIo(tcp_fd);
    let ai = match p9r1_direct_client(&mut io, dom, user, "rcpu", &k_u, &ent_auth) {
        Ok(a) => a,
        Err(e) => {
            let _ = r::close(tcp_fd);
            return Err(e);
        }
    };
    let tls_cfg = ClientConfig {
        psk: Some((b"p9r1-rcpu".to_vec(), ai.secret.to_vec())),
        ..ClientConfig::default()
    };
    let secrets = match client_handshake(&mut io, &tls_cfg, &ent_tls) {
        Ok(s) => s,
        Err(e) => {
            let _ = r::close(tcp_fd);
            return Err(e);
        }
    };
    let (tls_data, tls_ctl) = match devtls::attach(tcp_fd, &secrets) {
        Ok(p) => p,
        Err(e) => {
            let _ = r::close(tcp_fd);
            return Err(e);
        }
    };
    let _ = r::close(tcp_fd);

    let hdr = format!("RCPU1 1 {cmd}\n");
    write_all(tls_data, hdr.as_bytes())?;
    let ack = read_line(tls_data)?;
    if !ack.starts_with("OK") {
        let _ = r::close(tls_data);
        let _ = r::close(tls_ctl);
        return Err("cpu: server rejected session");
    }

    let tx_lock = Arc::new(Mutex::new(()));
    let tx_in = Arc::clone(&tx_lock);
    let no_stdin = !cmd.is_empty();
    let _stdin_thread = if no_stdin {
        let _g = tx_in.lock();
        let _ = rcpu::write_frame(&mut FdIo(tls_data), CHAN_STDIN, &[]);
        None
    } else {
        Some(
            spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match r::read(0, &mut buf) {
                        Ok(0) | Err(_) => {
                            let _g = tx_in.lock();
                            let _ = rcpu::write_frame(&mut FdIo(tls_data), CHAN_STDIN, &[]);
                            break;
                        }
                        Ok(n) => {
                            let _g = tx_in.lock();
                            if rcpu::write_frame(&mut FdIo(tls_data), CHAN_STDIN, &buf[..n]).is_err() {
                                break;
                            }
                        }
                    }
                }
            })
            .map_err(|_| "cpu: spawn stdin failed")?,
        )
    };

    let mut srv = Srv::new(LocalFs::new(export_root), 32_768);
    let mut reply_buf = vec![0u8; 32_768];
    let mut reader = FdIo(tls_data);
    let mut remote_err = false;

    while let Ok((chan, payload)) = rcpu::read_frame(&mut reader) {
        match chan {
            CHAN_STDOUT => {
                let _ = write_all(1, &payload);
            }
            CHAN_9P_C2S => {
                if let Ok(n) = srv.handle(&payload, &mut reply_buf) {
                    let _g = tx_lock.lock();
                    if rcpu::write_frame(&mut FdIo(tls_data), CHAN_9P_S2C, &reply_buf[..n]).is_err() {
                        break;
                    }
                }
            }
            CHAN_EXIT => {
                remote_err = !payload.is_empty();
                break;
            }
            _ => {}
        }
    }

    {
        let _g = tx_lock.lock();
        let _ = r::write(tls_ctl, b"alert 1 0");
    }
    let _ = r::close(tls_data);
    let _ = r::close(tls_ctl);
    if remote_err {
        Err("remote command failed")
    } else {
        Ok(())
    }
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut opts = r::Opts::new(args.iter());
    let mut server_mode = false;
    let mut once = false;
    let mut host: Option<String> = None;
    let mut listen_addr = String::from("tcp!*!17019");
    let mut user = cmds::creds::default_user();
    let mut pass_arg: Option<String> = None;
    let mut dom = String::from("planr.local");
    let mut export_root = String::from("/");
    let mut cmd_opt: Option<String> = None;

    while let Some(opt) = opts.next() {
        match opt {
            'R' => server_mode = true,
            '1' => once = true,
            'h' => {
                let v = opts.arg().ok_or("usage: cpu -h host [-u user] [-p pass] [-c cmd]")?;
                host = Some(String::from_utf8_lossy(v).into_owned());
            }
            'a' => {
                let v = opts.arg().ok_or("usage: cpu -R [-a addr] [-u user] [-p pass] [-1]")?;
                listen_addr = String::from_utf8_lossy(v).into_owned();
            }
            'u' => {
                let v = opts.arg().ok_or("usage: cpu [-u user]")?;
                user = String::from_utf8_lossy(v).into_owned();
            }
            'p' => {
                let v = opts.arg().ok_or("usage: cpu [-p pass]")?;
                pass_arg = Some(String::from_utf8_lossy(v).into_owned());
            }
            'D' => {
                let v = opts.arg().ok_or("usage: cpu [-D dom]")?;
                dom = String::from_utf8_lossy(v).into_owned();
            }
            'e' => {
                let v = opts.arg().ok_or("usage: cpu [-e export_root]")?;
                export_root = String::from_utf8_lossy(v).into_owned();
            }
            'c' => {
                let v = opts.arg().ok_or("usage: cpu [-c cmd]")?;
                cmd_opt = Some(String::from_utf8_lossy(v).into_owned());
            }
            _ => return Err("usage: cpu -R [-a addr] [-1] | cpu -h host [-u user] [-p pass] [-c cmd]"),
        }
    }

    let rest: Vec<String> = opts
        .rest()
        .into_iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();

    let pass = cmds::creds::password(pass_arg.as_deref())?;

    if server_mode {
        let k_u = derive_user_key(pass.as_bytes(), &dom, &user);
        let listener = r::dial::announce(&listen_addr).map_err(|_| "cpu: announce failed")?;
        loop {
            let conn = listener.accept().map_err(|_| "cpu: accept failed")?;
            let fd = conn.into_data();
            if once {
                drop(listener);
                return handle_server_conn(fd, &user, k_u);
            }
            match r::rfork(F::PROC | F::FDG | F::NOWAIT) {
                Ok(0) => {
                    drop(listener);
                    let res = handle_server_conn(fd, &user, k_u);
                    r::exits(res.err().map(str::as_bytes))
                }
                Ok(_) | Err(_) => {
                    let _ = r::close(fd);
                }
            }
        }
    }

    let Some(h) = host else {
        r::eprintln!("usage: cpu -R [-a addr] [-1] | cpu -h host [-u user] [-p pass] [-c cmd]");
        return Err("usage");
    };
    let cmd = if let Some(c) = cmd_opt {
        c
    } else if !rest.is_empty() {
        rest.join(" ")
    } else {
        String::new()
    };
    run_client(&h, &user, &pass, &dom, &export_root, &cmd)
}

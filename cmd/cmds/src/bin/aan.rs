//! `aan`: Always-Available Network reconnectable framed stream proxy (`aan(8)`).
//!
//! Wraps a byte stream in sequenced, acknowledged frames over TCP so that if
//! the underlying TCP connection drops, the client automatically reconnects
//! and both sides retransmit any unacknowledged frames without losing data.
//!
//! Usage:
//! - Server: `aan [-1] -a addr cmd [args...]` (or `aan [-1] -a addr -e` echo mode)
//! - Client: `aan -c addr`

#![no_std]
#![no_main]

extern crate alloc;

use alloc::collections::VecDeque;
use alloc::ffi::CString;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use r::RforkFlags as F;
use r::thread::{Mutex, spawn};

r::main!(run);

const FLAG_DATA: u32 = 0;
const FLAG_CLOSE: u32 = 1;
const FLAG_DROP_TEST: u32 = 2;

struct Frame {
    seq: u32,
    acked: u32,
    flags: u32,
    data: Vec<u8>,
}

fn write_all(fd: r::Fd, mut buf: &[u8]) -> Result<(), &'static str> {
    while !buf.is_empty() {
        let n = r::write(fd, buf).map_err(|_| "aan: write failed")?;
        if n == 0 {
            return Err("aan: short write");
        }
        buf = &buf[n..];
    }
    Ok(())
}

fn read_exact(fd: r::Fd, mut buf: &mut [u8]) -> Result<(), &'static str> {
    while !buf.is_empty() {
        let n = r::read(fd, buf).map_err(|_| "aan: read failed")?;
        if n == 0 {
            return Err("aan: eof");
        }
        buf = &mut buf[n..];
    }
    Ok(())
}

fn write_frame(fd: r::Fd, f: &Frame) -> Result<(), &'static str> {
    let len = u32::try_from(f.data.len()).map_err(|_| "aan: frame too large")?;
    let mut hdr = [0u8; 16];
    hdr[0..4].copy_from_slice(&len.to_be_bytes());
    hdr[4..8].copy_from_slice(&f.seq.to_be_bytes());
    hdr[8..12].copy_from_slice(&f.acked.to_be_bytes());
    hdr[12..16].copy_from_slice(&f.flags.to_be_bytes());
    write_all(fd, &hdr)?;
    if !f.data.is_empty() {
        write_all(fd, &f.data)?;
    }
    Ok(())
}

fn read_frame(fd: r::Fd) -> Result<Frame, &'static str> {
    let mut hdr = [0u8; 16];
    read_exact(fd, &mut hdr)?;
    let len = usize::try_from(u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]])).map_err(|_| "bad len")?;
    let seq = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
    let acked = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    let flags = u32::from_be_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
    if len > 65536 {
        return Err("aan: frame overflow");
    }
    let mut data = vec![0u8; len];
    if len > 0 {
        read_exact(fd, &mut data)?;
    }
    Ok(Frame {
        seq,
        acked,
        flags,
        data,
    })
}

struct AanState {
    next_seq: u32,
    last_rx: u32,
    peer_acked: u32,
    unacked: VecDeque<(u32, u32, Vec<u8>)>,
    local_eof: bool,
    peer_eof: bool,
}

impl AanState {
    const fn new() -> Self {
        Self {
            next_seq: 1,
            last_rx: 0,
            peer_acked: 0,
            unacked: VecDeque::new(),
            local_eof: false,
            peer_eof: false,
        }
    }

    fn note_peer_ack(&mut self, acked: u32) {
        if acked > self.peer_acked {
            self.peer_acked = acked;
            while let Some((s, _, _)) = self.unacked.front() {
                if *s <= acked {
                    self.unacked.pop_front();
                } else {
                    break;
                }
            }
        }
    }

    fn enqueue(&mut self, flags: u32, data: Vec<u8>) -> Frame {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.unacked.push_back((seq, flags, data.clone()));
        Frame {
            seq,
            acked: self.last_rx,
            flags,
            data,
        }
    }
}

fn pump_connection(net_fd: r::Fd, state: &Arc<Mutex<AanState>>, tx_lock: &Arc<Mutex<()>>, local_out: r::Fd) -> bool {
    // 1. Retransmit all unacked frames (and send an empty ack sync frame).
    {
        let replay: Vec<Frame> = {
            let st = state.lock();
            let mut v: Vec<Frame> = st
                .unacked
                .iter()
                .map(|(seq, flags, data)| Frame {
                    seq: *seq,
                    acked: st.last_rx,
                    flags: *flags,
                    data: data.clone(),
                })
                .collect();
            if v.is_empty() {
                v.push(Frame {
                    seq: 0,
                    acked: st.last_rx,
                    flags: FLAG_DATA,
                    data: Vec::new(),
                });
            }
            v
        };
        let _g = tx_lock.lock();
        for f in &replay {
            if write_frame(net_fd, f).is_err() {
                return false;
            }
        }
    }

    // 2. Read incoming frames until clean peer close or TCP error.
    loop {
        let Ok(f) = read_frame(net_fd) else {
            return false;
        };
        let mut send_ack = false;
        let mut to_write: Option<Vec<u8>> = None;
        let mut done = false;
        {
            let mut st = state.lock();
            st.note_peer_ack(f.acked);
            if f.flags == FLAG_DROP_TEST {
                // Deliberate mid-stream disconnect to test reconnect recovery.
                return false;
            }
            if f.seq > 0 {
                if f.seq == st.last_rx + 1 {
                    st.last_rx = f.seq;
                    if f.flags == FLAG_CLOSE {
                        st.peer_eof = true;
                        done = true;
                    } else if !f.data.is_empty() {
                        to_write = Some(f.data);
                    }
                }
                send_ack = true;
            }
        }
        if let Some(bytes) = to_write {
            let _ = write_all(local_out, &bytes);
        }
        if send_ack {
            let ack = state.lock().last_rx;
            let ack_frame = Frame {
                seq: 0,
                acked: ack,
                flags: FLAG_DATA,
                data: Vec::new(),
            };
            let _g = tx_lock.lock();
            if write_frame(net_fd, &ack_frame).is_err() {
                return false;
            }
        }
        if done {
            return true;
        }
    }
}

#[allow(clippy::too_many_lines)]
fn run_client(addr: &str, drop_once: bool) -> Result<(), &'static str> {
    let state = Arc::new(Mutex::new(AanState::new()));
    let tx_lock = Arc::new(Mutex::new(()));
    let cur_fd: Arc<Mutex<Option<r::Fd>>> = Arc::new(Mutex::new(None));

    let st_in = Arc::clone(&state);
    let tx_in = Arc::clone(&tx_lock);
    let fd_in = Arc::clone(&cur_fd);
    let _in_thread = spawn(move || {
        let mut buf = [0u8; 4096];
        let mut dropped = false;
        loop {
            match r::read(0, &mut buf) {
                Ok(0) | Err(_) => {
                    let f = {
                        let mut st = st_in.lock();
                        st.local_eof = true;
                        st.enqueue(FLAG_CLOSE, Vec::new())
                    };
                    if let Some(fd) = *fd_in.lock() {
                        let _g = tx_in.lock();
                        let _ = write_frame(fd, &f);
                    }
                    break;
                }
                Ok(n) => {
                    let f = st_in.lock().enqueue(FLAG_DATA, buf[..n].to_vec());
                    if let Some(fd) = *fd_in.lock() {
                        let _g = tx_in.lock();
                        let _ = write_frame(fd, &f);
                        if drop_once && !dropped {
                            dropped = true;
                            let drop_f = Frame {
                                seq: 0,
                                acked: st_in.lock().last_rx,
                                flags: FLAG_DROP_TEST,
                                data: Vec::new(),
                            };
                            let _ = write_frame(fd, &drop_f);
                        }
                    }
                }
            }
        }
    })
    .map_err(|_| "aan: spawn stdin failed")?;

    let dial_addr = r::dial::netmkaddr(addr, Some("tcp"), Some("17021"));
    for _attempt in 0..20 {
        let Ok(conn) = r::dial::dial(&dial_addr, None) else {
            let _ = r::sleep(100);
            continue;
        };
        let fd = conn.into_data();
        *cur_fd.lock() = Some(fd);
        let finished = pump_connection(fd, &state, &tx_lock, 1);
        *cur_fd.lock() = None;
        let _ = r::close(fd);
        if finished {
            return Ok(());
        }
        let _ = r::sleep(50);
    }
    Err("aan: reconnect limit exceeded")
}

#[allow(clippy::too_many_lines)]
fn run_server(addr: &str, cmd: &[String]) -> Result<(), &'static str> {
    let listener = r::dial::announce(addr).map_err(|_| "aan: announce failed")?;

    // Start local backend command (or echo pipe if no cmd given).
    let [in_r, in_w] = r::pipe().map_err(|_| "aan: pipe failed")?;
    let [out_r, out_w] = r::pipe().map_err(|_| "aan: pipe failed")?;

    let child_pid = if cmd.is_empty() {
        // Built-in echo worker.
        let _ = spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match r::read(in_r, &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if write_all(out_w, &buf[..n]).is_err() {
                            break;
                        }
                    }
                }
            }
            let _ = r::close(in_r);
            let _ = r::close(out_w);
        });
        None
    } else {
        match r::rfork(F::PROC | F::FDG) {
            Err(_) => return Err("aan: rfork child failed"),
            Ok(0) => {
                drop(listener);
                let _ = r::close(in_w);
                let _ = r::close(out_r);
                let _ = r::dup(in_r, Some(0));
                let _ = r::dup(out_w, Some(1));
                let _ = r::dup(out_w, Some(2));
                let _ = r::close(in_r);
                let _ = r::close(out_w);
                let cargs: Vec<CString> = cmd.iter().filter_map(|s| r::cstr(s.as_bytes()).ok()).collect();
                let refs: Vec<&core::ffi::CStr> = cargs.iter().map(CString::as_c_str).collect();
                let err = r::exec_path(cmd[0].as_bytes(), &refs);
                r::exits(Some(err.as_bytes()))
            }
            Ok(pid) => {
                let _ = r::close(in_r);
                let _ = r::close(out_w);
                Some(pid)
            }
        }
    };

    let state = Arc::new(Mutex::new(AanState::new()));
    let tx_lock = Arc::new(Mutex::new(()));
    let cur_fd: Arc<Mutex<Option<r::Fd>>> = Arc::new(Mutex::new(None));

    let st_out = Arc::clone(&state);
    let tx_out = Arc::clone(&tx_lock);
    let fd_out = Arc::clone(&cur_fd);
    let out_thread = spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match r::read(out_r, &mut buf) {
                Ok(0) | Err(_) => {
                    let f = {
                        let mut st = st_out.lock();
                        st.local_eof = true;
                        st.enqueue(FLAG_CLOSE, Vec::new())
                    };
                    if let Some(fd) = *fd_out.lock() {
                        let _g = tx_out.lock();
                        let _ = write_frame(fd, &f);
                    }
                    break;
                }
                Ok(n) => {
                    let f = st_out.lock().enqueue(FLAG_DATA, buf[..n].to_vec());
                    if let Some(fd) = *fd_out.lock() {
                        let _g = tx_out.lock();
                        let _ = write_frame(fd, &f);
                    }
                }
            }
        }
        let _ = r::close(out_r);
    })
    .map_err(|_| "aan: spawn stdout failed")?;

    loop {
        let conn = listener.accept().map_err(|_| "aan: accept failed")?;
        let fd = conn.into_data();
        *cur_fd.lock() = Some(fd);
        let peer_closed = pump_connection(fd, &state, &tx_lock, in_w);
        if peer_closed {
            // Close child's stdin and wait for stdout EOF + CLOSE frame to flush.
            let _ = r::close(in_w);
            out_thread.join();
            // Flush any final CLOSE frame that raced with out_thread.
            let rem: Vec<Frame> = {
                let st = state.lock();
                st.unacked
                    .iter()
                    .map(|(s, fl, d)| Frame {
                        seq: *s,
                        acked: st.last_rx,
                        flags: *fl,
                        data: d.clone(),
                    })
                    .collect()
            };
            {
                let _g = tx_lock.lock();
                for f in &rem {
                    let _ = write_frame(fd, f);
                }
            }
            *cur_fd.lock() = None;
            let _ = r::close(fd);
            if let Some(_pid) = child_pid {
                let _ = r::wait();
            }
            return Ok(());
        }
        *cur_fd.lock() = None;
        let _ = r::close(fd);
    }
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut opts = r::Opts::new(args.iter());
    let mut client_addr: Option<String> = None;
    let mut server_addr: Option<String> = None;
    let mut drop_once = false;

    while let Some(opt) = opts.next() {
        match opt {
            'c' => {
                let v = opts.arg().ok_or("usage: aan -c addr | aan -a addr [cmd ...]")?;
                client_addr = Some(String::from_utf8_lossy(v).into_owned());
            }
            'a' => {
                let v = opts.arg().ok_or("usage: aan -c addr | aan -a addr [cmd ...]")?;
                server_addr = Some(String::from_utf8_lossy(v).into_owned());
            }
            'D' => drop_once = true,
            'm' => {
                let _ = opts.arg();
            }
            _ => return Err("usage: aan [-D] -c addr | aan -a addr [cmd ...]"),
        }
    }

    let rest: Vec<String> = opts
        .rest()
        .into_iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();

    if let Some(addr) = client_addr {
        run_client(&addr, drop_once)
    } else if let Some(addr) = server_addr {
        run_server(&addr, &rest)
    } else {
        r::eprintln!("usage: aan [-D] -c addr | aan -a addr [cmd ...]");
        Err("usage")
    }
}

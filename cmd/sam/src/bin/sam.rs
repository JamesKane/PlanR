//! `sam` — Plan R structural text editor (headless `-d` mode and `samterm` backend).

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use r::{Access, Fd, OpenFlags, OpenMode, RforkFlags};
use sam::engine::{Range, SamIo, SamSession, eval_address};
use sam::proto::{HostMsg, TermMsg};

const STDIN: Fd = 0;
const STDOUT: Fd = 1;
const STDERR: Fd = 2;

struct Plan9Io {
    /// If `Some(fd)`, send output via `HostMsg::Out` to `samterm`; else write to stdout.
    term_tx: Option<Fd>,
}

impl Plan9Io {
    fn write_all(fd: Fd, data: &[u8]) {
        let mut off = 0;
        while off < data.len() {
            match r::write(fd, &data[off..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => off += n,
            }
        }
    }
}

impl SamIo for Plan9Io {
    fn read_file(&mut self, path: &str) -> Result<String, String> {
        let c = r::cstr(path.as_bytes()).map_err(|_| String::from("bad path"))?;
        let fd = r::open(
            &c,
            OpenMode {
                access: Access::Read,
                flags: OpenFlags::empty(),
            },
        )
        .map_err(|_| format!("cannot open {path}"))?;
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match r::read(fd, &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
            }
        }
        let _ = r::close(fd);
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    fn write_file(&mut self, path: &str, data: &str) -> Result<(), String> {
        let c = r::cstr(path.as_bytes()).map_err(|_| String::from("bad path"))?;
        let fd = r::create(
            &c,
            OpenMode {
                access: Access::Write,
                flags: OpenFlags::TRUNC,
            },
            0o664,
        )
        .map_err(|_| format!("cannot create {path}"))?;
        Self::write_all(fd, data.as_bytes());
        let _ = r::close(fd);
        Ok(())
    }

    fn run_shell(&mut self, cmd: &str, stdin: Option<&str>) -> Result<String, String> {
        let [out_r, out_w] = r::pipe().map_err(|_| String::from("pipe failed"))?;
        let in_pipe = if stdin.is_some() {
            Some(r::pipe().map_err(|_| String::from("pipe failed"))?)
        } else {
            None
        };
        let pid =
            r::thread::rfork_proc(RforkFlags::PROC | RforkFlags::FDG).map_err(|_| String::from("rfork failed"))?;
        if pid == 0 {
            if let Some([in_r, in_w]) = in_pipe {
                let _ = r::dup(in_r, Some(STDIN));
                let _ = r::close(in_r);
                let _ = r::close(in_w);
            }
            let _ = r::dup(out_w, Some(STDOUT));
            let _ = r::dup(out_w, Some(STDERR));
            let _ = r::close(out_r);
            let _ = r::close(out_w);
            if let (Ok(p), Ok(a0), Ok(a1), Ok(a2)) = (
                r::cstr(b"/bin/rc"),
                r::cstr(b"rc"),
                r::cstr(b"-c"),
                r::cstr(cmd.as_bytes()),
            ) {
                let _ = r::exec(&p, &[&a0, &a1, &a2]);
            }
            r::exits(Some(b"exec failed"));
        }
        let _ = r::close(out_w);
        if let Some([in_r, in_w]) = in_pipe {
            let _ = r::close(in_r);
            if let Some(s) = stdin {
                Self::write_all(in_w, s.as_bytes());
            }
            let _ = r::close(in_w);
        }
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match r::read(out_r, &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
            }
        }
        let _ = r::close(out_r);
        let _ = r::wait();
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    fn output(&mut self, text: &str) {
        if let Some(tx) = self.term_tx {
            let msg = HostMsg::Out {
                text: String::from(text),
            };
            Self::write_all(tx, &msg.encode());
        } else {
            Self::write_all(STDOUT, text.as_bytes());
        }
    }
}

fn read_exact(fd: Fd, mut buf: &mut [u8]) -> bool {
    while !buf.is_empty() {
        match r::read(fd, buf) {
            Ok(0) | Err(_) => return false,
            Ok(n) => buf = &mut buf[n..],
        }
    }
    true
}

fn read_term_msg(fd: Fd) -> Option<TermMsg> {
    let mut hdr = [0u8; 5];
    if !read_exact(fd, &mut hdr) {
        return None;
    }
    let tag = hdr[0];
    let len = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    if len > 8 * 1024 * 1024 {
        return None;
    }
    let mut body = vec![0u8; len];
    if !read_exact(fd, &mut body) {
        return None;
    }
    TermMsg::decode(tag, &body)
}

fn send_all_sync(tx: Fd, session: &SamSession) {
    for (idx, f) in session.files.iter().enumerate() {
        let (p0, p1) = f.dot_chars();
        let msg = HostMsg::Sync {
            id: f.id,
            name: f.name.clone(),
            text: f.text.clone(),
            p0: u32::try_from(p0).unwrap_or(u32::MAX),
            p1: u32::try_from(p1).unwrap_or(u32::MAX),
            dirty: f.dirty,
            current: idx == session.current,
        };
        Plan9Io::write_all(tx, &msg.encode());
    }
}

fn run_headless(session: &mut SamSession) {
    let mut io = Plan9Io { term_tx: None };
    let mut input = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match r::read(STDIN, &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                input.extend_from_slice(&buf[..n]);
                // Execute as soon as braces are balanced and we have a trailing newline.
                if input.ends_with(b"\n") {
                    let text = String::from_utf8_lossy(&input).into_owned();
                    if braces_balanced(&text) {
                        input.clear();
                        if let Err(e) = session.exec(&text, &mut io) {
                            let err = format!("?{e}\n");
                            Plan9Io::write_all(STDERR, err.as_bytes());
                        }
                        if session.quit {
                            return;
                        }
                    }
                }
            }
        }
    }
    if !input.is_empty() {
        let text = String::from_utf8_lossy(&input).into_owned();
        if let Err(e) = session.exec(&text, &mut io) {
            let err = format!("?{e}\n");
            Plan9Io::write_all(STDERR, err.as_bytes());
        }
    }
}

fn braces_balanced(s: &str) -> bool {
    let mut depth = 0i32;
    for ch in s.chars() {
        match ch {
            '{' => depth += 1,
            '}' => depth -= 1,
            _ => {}
        }
    }
    depth <= 0
}

#[allow(clippy::too_many_lines)]
fn run_with_term(session: &mut SamSession, term_path: &str) -> Result<(), &'static str> {
    let [to_term_r, to_term_w] = r::pipe().map_err(|_| "pipe failed")?;
    let [from_term_r, from_term_w] = r::pipe().map_err(|_| "pipe failed")?;

    let pid = r::thread::rfork_proc(RforkFlags::PROC | RforkFlags::FDG).map_err(|_| "rfork failed")?;
    if pid == 0 {
        let _ = r::dup(to_term_r, Some(STDIN));
        let _ = r::dup(from_term_w, Some(STDOUT));
        let _ = r::close(to_term_r);
        let _ = r::close(to_term_w);
        let _ = r::close(from_term_r);
        let _ = r::close(from_term_w);
        if let (Ok(p), Ok(a0)) = (r::cstr(term_path.as_bytes()), r::cstr(b"samterm")) {
            let _ = r::exec(&p, &[&a0]);
        }
        r::exits(Some(b"samterm exec failed"));
    }

    let _ = r::close(to_term_r);
    let _ = r::close(from_term_w);

    session.ensure_current();
    send_all_sync(to_term_w, session);

    let mut io = Plan9Io {
        term_tx: Some(to_term_w),
    };

    while let Some(msg) = read_term_msg(from_term_r) {
        match msg {
            TermMsg::Cmd { text } => {
                let prev_ids: Vec<u32> = session.files.iter().map(|f| f.id).collect();
                if let Err(e) = session.exec(&text, &mut io) {
                    io.output(&format!("?{e}\n"));
                }
                for old in prev_ids {
                    if session.index_of(old).is_none() {
                        Plan9Io::write_all(to_term_w, &HostMsg::Close { id: old }.encode());
                    }
                }
                if session.quit {
                    Plan9Io::write_all(to_term_w, &HostMsg::Quit.encode());
                    break;
                }
                send_all_sync(to_term_w, session);
            }
            TermMsg::Edit { id, p0, p1, text } => {
                if let Some(idx) = session.index_of(id) {
                    session.files[idx].replace_chars(p0 as usize, p1 as usize, &text);
                    send_all_sync(to_term_w, session);
                }
            }
            TermMsg::Select { id, p0, p1 } => {
                if let Some(idx) = session.index_of(id) {
                    let b0 = session.files[idx]
                        .text
                        .char_indices()
                        .nth(p0 as usize)
                        .map_or(session.files[idx].text.len(), |(b, _)| b);
                    let b1 = session.files[idx]
                        .text
                        .char_indices()
                        .nth(p1 as usize)
                        .map_or(session.files[idx].text.len(), |(b, _)| b);
                    session.files[idx].dot = Range::new(b0, b1.max(b0));
                }
            }
            TermMsg::Switch { id } => {
                if let Some(idx) = session.index_of(id) {
                    session.current = idx;
                    send_all_sync(to_term_w, session);
                }
            }
            TermMsg::Write { id } => {
                if let Some(idx) = session.index_of(id) {
                    session.current = idx;
                    if let Err(e) = session.exec("w\n", &mut io) {
                        io.output(&format!("?{e}\n"));
                    }
                    send_all_sync(to_term_w, session);
                }
            }
            TermMsg::CloseReq { id } => {
                if let Some(idx) = session.index_of(id) {
                    session.files.remove(idx);
                    if session.current >= session.files.len() && !session.files.is_empty() {
                        session.current = session.files.len() - 1;
                    }
                    Plan9Io::write_all(to_term_w, &HostMsg::Close { id }.encode());
                    send_all_sync(to_term_w, session);
                }
            }
            TermMsg::OpenReq { name, addr } => {
                if name.is_empty() {
                    let id = session.next_id;
                    session.next_id += 1;
                    session
                        .files
                        .push(sam::engine::Buffer::new(id, String::new(), String::new()));
                    session.current = session.files.len() - 1;
                } else {
                    session.open_file(&name, &mut io);
                    if !addr.is_empty()
                        && let Ok(Some(r)) = eval_address(session, &addr)
                        && let Some(b) = session.cur_buf_mut()
                    {
                        b.dot = r;
                    }
                }
                send_all_sync(to_term_w, session);
            }
            TermMsg::Quit => break,
        }
    }

    let _ = r::close(to_term_w);
    let _ = r::close(from_term_r);
    let _ = r::wait();
    Ok(())
}

r::main!(run);

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut headless = false;
    let mut term_path = String::from("/bin/samterm");
    let mut opts = r::Opts::new(args.iter());
    while let Some(opt) = opts.next() {
        match opt {
            'd' => headless = true,
            't' => {
                if let Some(a) = opts.arg() {
                    term_path = String::from_utf8_lossy(a).into_owned();
                }
            }
            _ => {}
        }
    }
    let files: Vec<String> = opts
        .rest()
        .into_iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();

    let mut session = SamSession::new();
    let mut io = Plan9Io { term_tx: None };
    for f in &files {
        session.open_file(f, &mut io);
    }
    if session.files.is_empty() {
        session.ensure_current();
    }

    if headless {
        run_headless(&mut session);
        return Ok(());
    }

    run_with_term(&mut session, &term_path)
}

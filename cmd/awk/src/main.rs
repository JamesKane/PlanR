//! `awk [-F fieldsep] [-d] [-safe] [-v var=value] [-f programfile | 'program'] [file ...]`,
//! ported from 9front's `/sys/src/cmd/awk` (`main.c`, `popen.c`).

#![no_std]
#![no_main]
#![allow(clippy::result_large_err)]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use awk::{HANDLE_STDERR, HANDLE_STDIN, HANDLE_STDOUT, Io, RunConfig, RunOutcome, is_clvar, parse, run, unescape_cl};
use r::{Access, Bin, Bout, Fd, File, OpenFlags, OpenMode, RforkFlags, Whence};

r::main!(entry);

const READ: OpenMode = OpenMode {
    access: Access::Read,
    flags: OpenFlags::empty(),
};

const WRITE: OpenMode = OpenMode {
    access: Access::Write,
    flags: OpenFlags::empty(),
};

enum Stream {
    In { bin: Bin<File>, fd: Fd, pid: Option<u64> },
    Out { bout: Bout<File>, fd: Fd, pid: Option<u64> },
}

struct PlanRIo {
    stdin: Bin<File>,
    stdout: Bout<File>,
    stderr: Bout<File>,
    streams: Vec<Option<Stream>>,
    exited_pids: Vec<(u64, bool)>,
    cmdname: String,
}

impl PlanRIo {
    fn new(cmdname: String) -> Self {
        Self {
            stdin: Bin::new(r::STDIN),
            stdout: Bout::new(r::STDOUT),
            stderr: Bout::new(r::STDERR),
            streams: Vec::new(),
            exited_pids: Vec::new(),
            cmdname,
        }
    }

    fn alloc_stream(&mut self, s: Stream) -> usize {
        for (i, slot) in self.streams.iter_mut().enumerate() {
            if slot.is_none() {
                *slot = Some(s);
                return i + 3;
            }
        }
        let id = self.streams.len() + 3;
        self.streams.push(Some(s));
        id
    }

    fn wait_for(&mut self, pid: u64) -> i32 {
        if let Some(pos) = self.exited_pids.iter().position(|&(p, _)| p == pid) {
            let (_, failed) = self.exited_pids.remove(pos);
            return i32::from(failed);
        }
        loop {
            let Ok(w) = r::wait() else {
                return -1;
            };
            let failed = !w.status().is_empty();
            if w.pid == pid {
                return i32::from(failed);
            }
            self.exited_pids.push((w.pid, failed));
        }
    }

    fn spawn_pipe(&mut self, cmd: &str, read_mode: bool) -> Result<usize, String> {
        let [p0, p1] = r::pipe().map_err(|e| format!("{e}"))?;
        let (myside, hisside, target_fd) = if read_mode { (p0, p1, 1) } else { (p1, p0, 0) };
        let pid = r::rfork(RforkFlags::PROC | RforkFlags::FDG | RforkFlags::ENVG).map_err(|e| {
            let _ = r::close(p0);
            let _ = r::close(p1);
            format!("{e}")
        })?;
        if pid == 0 {
            let _ = r::close(myside);
            let _ = r::dup(hisside, Some(target_fd));
            let _ = r::close(hisside);
            for fd in 3..40 {
                let _ = r::close(fd);
            }
            if let Ok(c_cmd) = r::cstr(cmd.as_bytes()) {
                let _ = r::exec(c"/bin/rc", &[c"rc", c"-c", &c_cmd]);
            }
            r::exits(Some(b"exec failed"));
        }
        let _ = r::close(hisside);
        let stream = if read_mode {
            Stream::In {
                bin: Bin::new(File(myside)),
                fd: myside,
                pid: Some(pid),
            }
        } else {
            Stream::Out {
                bout: Bout::new(File(myside)),
                fd: myside,
                pid: Some(pid),
            }
        };
        Ok(self.alloc_stream(stream))
    }
}

impl Io for PlanRIo {
    fn open_read(&mut self, path: &str) -> Result<usize, String> {
        let c = r::cstr(path.as_bytes()).map_err(|e| format!("{e}"))?;
        let fd = r::open(&c, READ).map_err(|e| format!("{e}"))?;
        Ok(self.alloc_stream(Stream::In {
            bin: Bin::new(File(fd)),
            fd,
            pid: None,
        }))
    }

    fn open_write(&mut self, path: &str, append: bool) -> Result<usize, String> {
        let c = r::cstr(path.as_bytes()).map_err(|e| format!("{e}"))?;
        let fd = if append {
            match r::open(&c, WRITE) {
                Ok(fd) => {
                    let _ = r::seek(fd, 0, Whence::End);
                    fd
                }
                Err(_) => r::create(&c, WRITE, 0o666).map_err(|e| format!("{e}"))?,
            }
        } else {
            r::create(&c, WRITE, 0o666).map_err(|e| format!("{e}"))?
        };
        Ok(self.alloc_stream(Stream::Out {
            bout: Bout::new(File(fd)),
            fd,
            pid: None,
        }))
    }

    fn open_pipe_read(&mut self, cmd: &str) -> Result<usize, String> {
        self.spawn_pipe(cmd, true)
    }

    fn open_pipe_write(&mut self, cmd: &str) -> Result<usize, String> {
        self.spawn_pipe(cmd, false)
    }

    fn read_byte(&mut self, handle: usize) -> Option<u8> {
        if handle == HANDLE_STDIN {
            return self.stdin.getc().ok().flatten();
        }
        let stream = self.streams.get_mut(handle - 3)?.as_mut()?;
        match stream {
            Stream::In { bin, .. } => bin.getc().ok().flatten(),
            Stream::Out { .. } => None,
        }
    }

    fn write_all(&mut self, handle: usize, data: &[u8]) -> Result<(), String> {
        match handle {
            HANDLE_STDOUT => self.stdout.write(data).map_err(|e| format!("{e}")),
            HANDLE_STDERR => self.stderr.write(data).map_err(|e| format!("{e}")),
            h => {
                let Some(Some(Stream::Out { bout, .. })) = self.streams.get_mut(h - 3) else {
                    return Err(String::from("write to non-output stream"));
                };
                bout.write(data).map_err(|e| format!("{e}"))
            }
        }
    }

    fn flush(&mut self, handle: usize) -> Result<(), String> {
        match handle {
            HANDLE_STDOUT => self.stdout.flush().map_err(|e| format!("{e}")),
            HANDLE_STDERR => self.stderr.flush().map_err(|e| format!("{e}")),
            h => {
                if let Some(Some(Stream::Out { bout, .. })) = self.streams.get_mut(h - 3) {
                    bout.flush().map_err(|e| format!("{e}"))?;
                }
                Ok(())
            }
        }
    }

    fn close(&mut self, handle: usize) -> Result<i32, String> {
        if handle <= HANDLE_STDERR {
            return Ok(0);
        }
        let Some(slot) = self.streams.get_mut(handle - 3) else {
            return Ok(-1);
        };
        let Some(stream) = slot.take() else {
            return Ok(-1);
        };
        match stream {
            Stream::In { fd, pid, .. } => {
                let _ = r::close(fd);
                Ok(pid.map_or(0, |p| self.wait_for(p)))
            }
            Stream::Out { mut bout, fd, pid } => {
                let _ = bout.flush();
                let _ = r::close(fd);
                Ok(pid.map_or(0, |p| self.wait_for(p)))
            }
        }
    }

    fn system(&mut self, cmd: &str) -> i32 {
        let _ = self.stdout.flush();
        let Ok(pid) = r::rfork(RforkFlags::PROC | RforkFlags::FDG | RforkFlags::ENVG) else {
            return -1;
        };
        if pid == 0 {
            if let Ok(c_cmd) = r::cstr(cmd.as_bytes()) {
                let _ = r::exec(c"/bin/rc", &[c"rc", c"-c", &c_cmd]);
            }
            r::exits(Some(b"exec"));
        }
        self.wait_for(pid)
    }

    fn environ(&mut self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let Ok(fd) = r::open(c"/env", READ) else {
            return out;
        };
        if let Ok(entries) = r::dirreadall(fd) {
            for e in entries {
                if e.name.starts_with("fn#") {
                    continue;
                }
                if let Some(val) = r::getenv(e.name.as_bytes()) {
                    out.push((e.name, String::from_utf8_lossy(&val).into_owned()));
                }
            }
        }
        let _ = r::close(fd);
        out
    }

    fn random_seed(&mut self) -> u64 {
        r::nsec()
    }

    fn warn(&mut self, msg: &str) {
        let _ = self.stdout.flush();
        let _ = self.stderr.print(format_args!("{}: {msg}\n", self.cmdname));
        let _ = self.stderr.flush();
    }
}

fn read_prog_file(path: &str) -> Result<String, String> {
    if path == "-" {
        let mut data = Vec::new();
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = r::read(r::STDIN.0, &mut buf) {
            data.extend_from_slice(&buf[..n]);
        }
        return Ok(String::from_utf8_lossy(&data).into_owned());
    }
    let c = r::cstr(path.as_bytes()).map_err(|_| format!("can't open file {path}"))?;
    let bytes = r::read_all(&c).map_err(|_| format!("can't open file {path}"))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[allow(clippy::too_many_lines)]
fn entry(cmdline: r::Args) -> Result<(), &'static str> {
    let args: Vec<String> = cmdline
        .iter()
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    let cmdname = args.first().cloned().unwrap_or_else(|| String::from("awk"));
    if args.len() <= 1 {
        r::eprintln!(
            "usage: {cmdname} [-F fieldsep] [-d] [-mf n] [-mr n] [-safe] [-v var=value] [-f programfile | 'program'] [file ...]"
        );
        r::exits(Some(b"usage"));
    }

    let mut cfg = RunConfig::default();
    let mut pfiles: Vec<String> = Vec::new();
    let mut idx = 1usize;

    while idx < args.len() && args[idx].starts_with('-') && args[idx].len() > 1 {
        let arg = &args[idx];
        if arg == "--" {
            idx += 1;
            break;
        }
        match arg.as_bytes()[1] {
            b's' if arg == "-safe" => cfg.safe = true,
            b'f' => {
                idx += 1;
                if idx >= args.len() {
                    r::eprintln!("{cmdname}: no program filename");
                    r::exits(Some(b"FATAL"));
                }
                pfiles.push(args[idx].clone());
            }
            b'F' => {
                let raw = if arg.len() > 2 {
                    &arg[2..]
                } else {
                    idx += 1;
                    args.get(idx).map_or("", String::as_str)
                };
                if raw == "t" {
                    cfg.fs = Some(String::from("\t"));
                } else if !raw.is_empty() {
                    cfg.fs = Some(unescape_cl(raw));
                } else {
                    r::eprintln!("{cmdname}: field separator FS is empty");
                }
            }
            b'v' => {
                if arg.len() == 2 && idx + 1 < args.len() {
                    idx += 1;
                    if is_clvar(&args[idx])
                        && let Some((k, v)) = args[idx].split_once('=')
                    {
                        cfg.vars.push((String::from(k), String::from(v)));
                    }
                }
            }
            b'd' => {}
            _ => {
                r::eprintln!("{cmdname}: unknown option {arg} ignored");
            }
        }
        idx += 1;
    }

    let mut program_src = String::new();
    if pfiles.is_empty() {
        if idx >= args.len() {
            r::eprintln!("{cmdname}: no program given");
            r::exits(Some(b"FATAL"));
        }
        program_src.clone_from(&args[idx]);
        idx += 1;
    } else {
        for pf in &pfiles {
            match read_prog_file(pf) {
                Ok(s) => {
                    program_src.push_str(&s);
                    program_src.push('\n');
                }
                Err(e) => {
                    r::eprintln!("{cmdname}: {e}");
                    r::exits(Some(b"FATAL"));
                }
            }
        }
    }

    cfg.argv.push(cmdname.clone());
    cfg.argv.extend(args[idx..].iter().cloned());

    let prog = match parse(&program_src, cfg.safe) {
        Ok(p) => p,
        Err(e) => {
            r::eprintln!("{cmdname}: {e}");
            r::exits(Some(b"syntax error"));
        }
    };

    let mut io = PlanRIo::new(cmdname.clone());
    match run(&prog, &cfg, &mut io) {
        RunOutcome::Exit(None) => Ok(()),
        RunOutcome::Exit(Some(status)) => r::exits(Some(status.as_bytes())),
        RunOutcome::Fatal(msg) => {
            r::eprintln!("{cmdname}: {msg}");
            r::exits(Some(b"FATAL"));
        }
    }
}

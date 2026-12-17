//! `mk [-f file] [-n] [-a] [-e] [-t] [-k] [-i] [-s] [-u] [-w file] [-d[egp]] [targets ...]`,
//! ported from 9front's `/sys/src/cmd/mk` (`main.c`, `plan9.c`).

#![no_std]
#![no_main]
#![allow(clippy::result_large_err)]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use mk::{Options, Sys, run};
use r::{Access, Bout, DirBuf, File, OpenFlags, OpenMode, RforkFlags};

r::main!(entry);

const READ: OpenMode = OpenMode {
    access: Access::Read,
    flags: OpenFlags::empty(),
};

const WRITE: OpenMode = OpenMode {
    access: Access::Write,
    flags: OpenFlags::empty(),
};

fn usage() -> ! {
    r::eprintln!("usage: mk [-f file] [-n] [-a] [-e] [-t] [-k] [-i] [-d[egp]] [targets ...]");
    r::exits(Some(b"error"))
}

struct PlanRSys {
    out: Bout<File>,
}

impl PlanRSys {
    fn new() -> Self {
        Self {
            out: Bout::new(r::STDOUT),
        }
    }

    fn export_env(env: &[(String, Vec<String>)]) {
        for (name, words) in env {
            let path = format!("/env/{name}");
            let Ok(cpath) = r::cstr(path.as_bytes()) else {
                continue;
            };
            if words.is_empty() {
                let _ = r::remove(&cpath);
                continue;
            }
            let Ok(fd) = r::create(&cpath, WRITE, 0o666) else {
                continue;
            };
            if words.len() == 1 {
                let b = words[0].as_bytes();
                let data = if b.is_empty() { b"\0" } else { b };
                let _ = r::write(fd, data);
            } else {
                let mut buf = Vec::new();
                for w in words {
                    buf.extend_from_slice(w.as_bytes());
                    buf.push(0);
                }
                let _ = r::write(fd, &buf);
            }
            let _ = r::close(fd);
        }
    }
}

impl Sys for PlanRSys {
    fn read_file(&mut self, path: &str) -> Result<String, String> {
        let c = r::cstr(path.as_bytes()).map_err(|e| format!("{e}"))?;
        let bytes = r::read_all(&c).map_err(|e| format!("{e}"))?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn mtime(&mut self, path: &str) -> Option<i64> {
        let c = r::cstr(path.as_bytes()).ok()?;
        let d = r::dirstat(&c).ok()?;
        let t = i64::from(d.mtime);
        Some(if t == 0 { 1 } else { t })
    }

    fn touch(&mut self, path: &str) -> Result<(), String> {
        let c = r::cstr(path.as_bytes()).map_err(|e| format!("{e}"))?;
        if r::dirstat(&c).is_ok() {
            let mut d = DirBuf::null();
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            {
                d.mtime = r::time::time() as u32;
            }
            r::dirwstat(&c, &d).map_err(|e| format!("{e}"))
        } else {
            let fd = r::create(&c, WRITE, 0o666).map_err(|e| format!("{e}"))?;
            let _ = r::close(fd);
            Ok(())
        }
    }

    fn remove(&mut self, path: &str) -> Result<(), String> {
        let c = r::cstr(path.as_bytes()).map_err(|e| format!("{e}"))?;
        r::remove(&c).map_err(|e| format!("{e}"))
    }

    fn cwd(&mut self) -> Option<String> {
        let fd = r::open(c".", READ).ok()?;
        let mut buf = [0u8; 512];
        let res = r::fd2path(fd, &mut buf).ok();
        let _ = r::close(fd);
        let n = res?;
        Some(String::from_utf8_lossy(&buf[..n]).into_owned())
    }

    fn now(&mut self) -> i64 {
        r::time::time()
    }

    fn pid(&mut self) -> u64 {
        r::getpid().unwrap_or(0)
    }

    fn read_env(&mut self) -> Vec<(String, Vec<String>)> {
        let _ = r::rfork(RforkFlags::ENVG);
        let mut out = Vec::new();
        let Ok(fd) = r::open(c"/env", READ) else {
            return out;
        };
        if let Ok(entries) = r::dirreadall(fd) {
            for e in entries {
                if e.length == 0 {
                    continue;
                }
                if let Some(raw_words) = r::getenv_list(e.name.as_bytes()) {
                    let words: Vec<String> = raw_words
                        .into_iter()
                        .map(|w| String::from_utf8_lossy(&w).into_owned())
                        .collect();
                    if !words.is_empty() {
                        out.push((e.name, words));
                    }
                }
            }
        }
        let _ = r::close(fd);
        out
    }

    fn spawn_sh(&mut self, recipe: &str, stop_on_err: bool, env: &[(String, Vec<String>)]) -> Result<u64, String> {
        let _ = self.out.flush();
        let pid = r::rfork(RforkFlags::PROC | RforkFlags::FDG | RforkFlags::ENVG).map_err(|e| format!("{e}"))?;
        if pid == 0 {
            Self::export_env(env);
            if let Ok(c_cmd) = r::cstr(recipe.as_bytes()) {
                if stop_on_err {
                    let _ = r::exec(c"/bin/rc", &[c"rc", c"-e", c"-Ic", &c_cmd]);
                } else {
                    let _ = r::exec(c"/bin/rc", &[c"rc", c"-Ic", &c_cmd]);
                }
            }
            r::exits(Some(b"exec"));
        }
        Ok(pid)
    }

    fn wait_any(&mut self) -> Option<(u64, String)> {
        let w = r::wait().ok()?;
        let status = String::from_utf8_lossy(w.status()).into_owned();
        Some((w.pid, status))
    }

    fn run_capture(&mut self, cmd: &str, env: &[(String, Vec<String>)]) -> Result<(String, bool), String> {
        let _ = self.out.flush();
        let [p0, p1] = r::pipe().map_err(|e| format!("{e}"))?;
        let pid = r::rfork(RforkFlags::PROC | RforkFlags::FDG | RforkFlags::ENVG).map_err(|e| {
            let _ = r::close(p0);
            let _ = r::close(p1);
            format!("{e}")
        })?;
        if pid == 0 {
            let _ = r::close(p0);
            let _ = r::dup(p1, Some(1));
            let _ = r::close(p1);
            Self::export_env(env);
            if let Ok(c_cmd) = r::cstr(cmd.as_bytes()) {
                let _ = r::exec(c"/bin/rc", &[c"rc", c"-Ic", &c_cmd]);
            }
            r::exits(Some(b"exec"));
        }
        let _ = r::close(p1);
        let mut data = Vec::new();
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = r::read(p0, &mut buf) {
            data.extend_from_slice(&buf[..n]);
        }
        let _ = r::close(p0);
        let ok = loop {
            match r::wait() {
                Ok(w) if w.pid == pid => break w.status().is_empty(),
                Ok(_) => {}
                Err(_) => break false,
            }
        };
        Ok((String::from_utf8_lossy(&data).into_owned(), ok))
    }

    fn write_out(&mut self, data: &[u8]) {
        let _ = self.out.write(data);
    }

    fn write_err(&mut self, data: &[u8]) {
        let _ = self.out.flush();
        let _ = r::write(r::STDERR.0, data);
    }
}

fn entry(cmdline: r::Args) -> Result<(), &'static str> {
    let args: Vec<String> = cmdline
        .iter()
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    let mut opts = Options::default();
    let mut i = 1usize;

    while i < args.len() && args[i].starts_with('-') && args[i].len() > 1 {
        let flag = args[i].clone();
        opts.mkflags.push(flag.clone());
        match flag.as_bytes()[1] {
            b'a' => opts.aflag = true,
            b'd' => {}
            b'e' => opts.explain = true,
            b'f' => {
                i += 1;
                if i >= args.len() || args[i].is_empty() {
                    usage();
                }
                opts.mkflags.push(args[i].clone());
                if !opts.files.contains(&args[i]) {
                    opts.files.push(args[i].clone());
                }
            }
            b'i' => opts.iflag = true,
            b'k' => opts.kflag = true,
            b'n' => opts.nflag = true,
            b's' => opts.sflag = true,
            b't' => opts.tflag = true,
            b'u' => opts.uflag = true,
            b'w' => {
                if flag.len() > 2 {
                    opts.whatif.push(String::from(&flag[2..]));
                } else {
                    i += 1;
                    if i >= args.len() {
                        usage();
                    }
                    opts.whatif.push(args[i].clone());
                    opts.mkflags.push(args[i].clone());
                }
            }
            _ => usage(),
        }
        i += 1;
    }

    for arg in &args[i..] {
        if arg.contains('=') {
            if !opts.mkflags.contains(arg) {
                opts.mkflags.push(arg.clone());
                opts.overrides.push(arg.clone());
            }
        } else {
            opts.targets.push(arg.clone());
            opts.mkargs.push(arg.clone());
        }
    }

    let mut sys = PlanRSys::new();
    let ok = run(opts, &mut sys);
    let _ = sys.out.flush();
    if ok {
        Ok(())
    } else {
        while r::wait().is_ok() {}
        Err("error")
    }
}

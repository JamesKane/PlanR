//! `listen` (`aux/listen`): announce a Plan 9 network address and spawn a
//! command for each accepted connection with stdin/stdout bound to the call.
//!
//! Usage: `listen [-1] addr cmd [args...]`

#![no_std]
#![no_main]

extern crate alloc;

use alloc::ffi::CString;
use alloc::string::String;
use alloc::vec::Vec;

use r::RforkFlags as F;

r::main!(run);

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut opts = r::Opts::new(args.iter());
    let mut once = false;

    while let Some(opt) = opts.next() {
        match opt {
            '1' => once = true,
            'q' | 't' => {} // accepted for Plan 9 script compatibility
            _ => return Err("usage: listen [-1] addr cmd [args...]"),
        }
    }

    let rest: Vec<String> = opts
        .rest()
        .into_iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();
    if rest.len() < 2 {
        r::eprintln!("usage: listen [-1] addr cmd [args...]");
        return Err("usage");
    }
    let addr = &rest[0];
    let cmd = &rest[1..];
    let listener = r::dial::announce(addr).map_err(|_| "listen: announce failed")?;

    loop {
        let conn = listener.accept().map_err(|_| "listen: accept failed")?;
        let fd = conn.into_data();
        if once {
            drop(listener);
            let _ = r::dup(fd, Some(0));
            let _ = r::dup(fd, Some(1));
            if fd > 2 {
                let _ = r::close(fd);
            }
            let cargs: Vec<CString> = cmd.iter().filter_map(|s| r::cstr(s.as_bytes()).ok()).collect();
            let refs: Vec<&core::ffi::CStr> = cargs.iter().map(CString::as_c_str).collect();
            let err = r::exec_path(cmd[0].as_bytes(), &refs);
            r::eprintln!("listen: exec failed: {}", r::Text(err.as_bytes()));
            return Err("exec failed");
        }
        match r::rfork(F::PROC | F::FDG | F::NOWAIT) {
            Ok(0) => {
                drop(listener);
                let _ = r::dup(fd, Some(0));
                let _ = r::dup(fd, Some(1));
                if fd > 2 {
                    let _ = r::close(fd);
                }
                let cargs: Vec<CString> = cmd.iter().filter_map(|s| r::cstr(s.as_bytes()).ok()).collect();
                let refs: Vec<&core::ffi::CStr> = cargs.iter().map(CString::as_c_str).collect();
                let err = r::exec_path(cmd[0].as_bytes(), &refs);
                r::exits(Some(err.as_bytes()))
            }
            Ok(_) | Err(_) => {
                let _ = r::close(fd);
            }
        }
    }
}

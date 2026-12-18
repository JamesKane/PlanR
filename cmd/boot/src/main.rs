//! `/boot/boot`, the first user process, as Plan 9's `boot` (`9/boot/
//! boot.c`) for a machine whose root is the boot archive: the kernel
//! starts it in a name space of nothing but `#/`, which holds the
//! archive, with the environment Plan 9's `init0` sets (`cputype`,
//! `service`, `terminal` and the boot configuration's settings). It opens
//! the console as descriptors 0, 1 and 2, binds the environment and
//! `#s`, and runs init: `/$cputype/init -t` (`-tm` with `-m`), or the
//! command in `$init`, split as `tokenize` splits it.
//!
//! What Plan 9's does to find, authenticate to and mount a root file
//! server, set the time from it and start swapping is not needed: the
//! root is already there, the clock is set by the kernel, and there is no
//! swap.

#![no_std]
#![no_main]
// libr's errors are their text, kept by value.
#![allow(clippy::result_large_err)]

extern crate alloc;

use alloc::ffi::CString;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::ffi::CStr;

use r::{Access, BindFlags, OpenFlags, OpenMode, Rerr, RforkFlags, Text};

r::main!(run);

const fn mode(access: Access) -> OpenMode {
    OpenMode {
        access,
        flags: OpenFlags::empty(),
    }
}

/// We should inherit the standard descriptors all referring to
/// `/dev/cons`, but are paranoid.
fn opencons() {
    for fd in 0..3 {
        let _ = r::close(fd);
    }
    let _ = r::bind(c"#c", c"/dev", BindFlags::BEFORE);
    let _ = r::open(c"/dev/cons", mode(Access::Read));
    let _ = r::open(c"/dev/cons", mode(Access::Write));
    let _ = r::open(c"/dev/cons", mode(Access::Write));
}

/// Init will build its name space anew; `#ec` would give the boot
/// configuration's `*` settings, which there are none of yet.
fn bindenvsrv() {
    let _ = r::bind(c"#ec", c"/env", BindFlags::empty());
    let _ = r::bind(c"#e", c"/env", BindFlags::BEFORE | BindFlags::CREATE);
    let _ = r::bind(c"#s", c"/srv/", BindFlags::CREATE);
}

/// The first line of `name`'s contents, or nothing.
fn readfile(name: &CStr) -> Vec<u8> {
    let Ok(fd) = r::open(name, mode(Access::Read)) else {
        return Vec::new();
    };
    let mut buf = [0u8; 64];
    let n = r::read(fd, &mut buf[..63]).unwrap_or(0);
    let _ = r::close(fd);
    buf[..n].to_vec()
}

fn fatal(s: &[u8]) -> ! {
    let msg = format!("{}: {Rerr}", Text(s));
    r::eprintln!("boot: {msg}");
    r::exits(Some(msg.as_bytes()))
}

fn run_wait(prog: &str, argv: &[&str]) -> bool {
    let Ok(p) = CString::new(prog.as_bytes()) else {
        return false;
    };
    let cargs: Vec<CString> = argv.iter().filter_map(|s| CString::new(s.as_bytes()).ok()).collect();
    let refs: Vec<&CStr> = cargs.iter().map(CString::as_c_str).collect();
    match r::rfork(RforkFlags::PROC | RforkFlags::FDG) {
        Ok(0) => {
            let _ = r::exec(&p, &refs);
            r::exits(Some(b"exec failed"));
        }
        Ok(pid) => {
            while let Ok(w) = r::wait() {
                if w.pid == pid {
                    return w.msg.is_empty();
                }
            }
            false
        }
        Err(_) => false,
    }
}

fn path_exists(path: &str) -> bool {
    let Ok(c) = CString::new(path.as_bytes()) else {
        return false;
    };
    if let Ok(fd) = r::open(&c, mode(Access::Read)) {
        let _ = r::close(fd);
        true
    } else {
        false
    }
}

/// Scans all `#S/sd*` storage units for a Plan R `fs` partition (handling
/// virtio-blk `sdF0`, primary/secondary `NVMe` `sdN0`/`sdO0`, and AHCI `sdE0`).
fn find_planr_fs_partition() -> Option<String> {
    let fd = r::open(c"#S", mode(Access::Read)).ok()?;
    let dirs = r::dirreadall(fd).unwrap_or_default();
    let _ = r::close(fd);
    let mut names: Vec<String> = dirs
        .into_iter()
        .filter(|d| d.is_dir() && d.name.starts_with("sd"))
        .map(|d| d.name)
        .collect();
    names.sort();
    // `fs` is only ever a partition with the Plan R gefs label or GUID (see
    // `gpt::Partition::is_planr_fs`), never a foreign Plan 9 partition.
    let found: Vec<String> = names
        .into_iter()
        .map(|unit| format!("/dev/{unit}/fs"))
        .filter(|c| path_exists(c))
        .collect();
    if found.len() > 1 {
        r::eprintln!(
            "boot: {} Plan R gefs partitions found ({}); using {}. Set root=<path> to choose",
            found.len(),
            found.join(", "),
            found[0]
        );
    }
    found.into_iter().next()
}

/// Discovers GPT partitions via `disk/parts`, starts `gefs` posting `#s/boot`,
/// and mounts the persistent `gefs` root on `/`.
fn try_mount_gefs_root(cputype: &str, root_spec: &str) -> bool {
    let _ = r::bind(c"#S", c"/dev", BindFlags::AFTER);
    let parts_bin = format!("/{cputype}/bin/disk/parts");
    let _ = run_wait(&parts_bin, &["parts"]);

    let dev = if root_spec.starts_with('/') || root_spec.starts_with('#') {
        if path_exists(root_spec) {
            Some(String::from(root_spec))
        } else {
            None
        }
    } else {
        find_planr_fs_partition()
    };
    let Some(fs_dev) = dev else {
        r::eprintln!(
            "boot: no gefs root found (looked for a Plan R gefs partition, or {root_spec}); \
             staying on the read-only archive root: nothing written to /usr or /tmp survives a reboot"
        );
        return false;
    };

    let gefs_bin = format!("/{cputype}/bin/gefs");
    if !run_wait(&gefs_bin, &["gefs", "-f", &fs_dev, "-s", "boot"]) {
        r::eprintln!("boot: gefs failed on {fs_dev}");
        return false;
    }
    let Ok(fd) = r::open(c"#s/boot", mode(Access::ReadWrite)) else {
        r::eprintln!("boot: cannot open #s/boot");
        return false;
    };
    let ok = r::mount(fd, None, c"/", BindFlags::CREATE, c"").is_ok();
    let _ = r::close(fd);
    if ok {
        let _ = r::chdir(c"/");
        r::println!("boot: mounted gefs root from {fs_dev}");
        true
    } else {
        r::eprintln!("boot: mount #s/boot on / failed");
        false
    }
}

fn run(args: r::Args) -> Result<(), &'static str> {
    opencons();
    bindenvsrv();
    let mut o = r::Opts::new(args.iter());
    let mut mflag = false;
    while let Some(c) = o.next() {
        // -k and -f choose how the root server is reached: not needed.
        if c == 'm' {
            mflag = true;
        }
    }
    let cputype = readfile(c"#e/cputype");
    if let Some(root_env) = r::getenv(b"root")
        && let Ok(spec) = core::str::from_utf8(&root_env)
        && !spec.is_empty()
        && spec != "archive"
        && let Ok(cpu) = core::str::from_utf8(&cputype)
    {
        let _ = try_mount_gefs_root(cpu.trim(), spec.trim());
    }
    execinit(&cputype, mflag)
}

/// Runs init, or `$init`.
fn execinit(cputype: &[u8], mflag: bool) -> ! {
    let cmd = match r::getenv(b"init") {
        Some(c) => c,
        None => format!("/{}/init -t{}", Text(cputype), if mflag { "m" } else { "" }).into_bytes(),
    };
    let mut iargv = r::tokenize(&cmd);
    iargv.truncate(15);
    let Some(file) = iargv.first().cloned() else {
        fatal(&cmd)
    };
    // Make iargv[0] the last element of the name.
    if let Some(i) = file.iter().rposition(|&c| c == b'/') {
        iargv[0] = file[i + 1..].to_vec();
    }
    let cargs: Vec<CString> = iargv.into_iter().filter_map(|a| CString::new(a).ok()).collect();
    let argv: Vec<&CStr> = cargs.iter().map(CString::as_c_str).collect();
    if let Ok(f) = CString::new(file.as_slice()) {
        let _ = r::exec(&f, &argv);
    }
    fatal(&file)
}

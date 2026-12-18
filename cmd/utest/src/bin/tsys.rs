//! libr's system layer, in a real process: directory entries, the
//! environment, `exec` through `$path`, `wait`, `postnote`, the pid and
//! the time. `/sys/test/run` runs it in the name space `/lib/namespace`
//! builds (`/dev`, `/env`, `/proc`).

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;

use r::{RforkFlags as F, Whom};

r::main!(run);

type Check = Result<(), &'static str>;

fn ensure(ok: bool, why: &'static str) -> Check {
    if ok { Ok(()) } else { Err(why) }
}

fn run(_: r::Args) -> Result<(), &'static str> {
    dirs()?;
    env()?;
    exec_path()?;
    notes()?;
    time()?;
    random()?;
    threads_and_dial()?;
    devcap()
}

fn dirs() -> Check {
    let d = r::dirstat(c"/dev/cons").map_err(|_| "dirstat failed")?;
    ensure(
        d.name == "cons" && !d.is_dir() && d.mode & 0o777 == 0o660,
        "dirstat of /dev/cons",
    )?;
    let root = r::dirstat(c"/").map_err(|_| "dirstat / failed")?;
    ensure(root.is_dir(), "/ is not a directory")?;
    let fd = r::open(c"/dev", READ).map_err(|_| "cannot open /dev")?;
    let all = r::dirreadall(fd).map_err(|_| "dirreadall failed")?;
    let f = r::dirfstat(fd).map_err(|_| "dirfstat failed")?;
    r::close(fd).map_err(|_| "close failed")?;
    ensure(f.is_dir(), "dirfstat of /dev")?;
    // `#c` and `#P` are both bound there.
    for want in ["cons", "consctl", "pid", "cputype"] {
        ensure(all.iter().any(|d| d.name == want), "an entry missing from /dev")?;
    }
    // The devices here take no wstat; the error is theirs, not ours.
    let mut n = r::DirBuf::null();
    n.name = "renamed".into();
    let e = r::dirwstat(c"/dev/null", &n).err().ok_or("wstat of /dev/null worked")?;
    ensure(e.as_bytes() == b"permission denied", "dirwstat's error")
}

const READ: r::OpenMode = r::OpenMode {
    access: r::Access::Read,
    flags: r::OpenFlags::empty(),
};

fn env() -> Check {
    r::putenv(b"tsys", b"one value").map_err(|_| "putenv failed")?;
    ensure(r::getenv(b"tsys").as_deref() == Some(&b"one value"[..]), "getenv")?;
    r::putenv_list(b"tsysl", &[b"a", b"b c", b""]).map_err(|_| "putenv_list failed")?;
    ensure(
        r::getenv(b"tsysl").as_deref() == Some(&b"a b c "[..]),
        "getenv of a list",
    )?;
    let l = r::getenv_list(b"tsysl").ok_or("getenv_list failed")?;
    ensure(l == [&b"a"[..], b"b c", b""], "getenv_list")?;
    ensure(r::getenv(b"no such variable").is_none(), "getenv of nothing")?;
    ensure(r::putenv(b"a/b", b"x").is_err(), "putenv of a bad name")?;
    r::remove(c"/env/tsys").map_err(|_| "remove failed")?;
    r::remove(c"/env/tsysl").map_err(|_| "remove failed")
}

/// Runs `name` through `$path` in a child; returns its exit status.
fn run_child(name: &[u8], argv: &[&core::ffi::CStr]) -> Result<Vec<u8>, &'static str> {
    match r::rfork(F::PROC | F::FDG) {
        Err(_) => Err("rfork failed"),
        Ok(0) => {
            let e = r::exec_path(name, argv);
            r::exits(Some(e.as_bytes()))
        }
        Ok(pid) => {
            let w = r::wait().map_err(|_| "wait failed")?;
            ensure(w.pid == pid, "wait gave another pid")?;
            Ok(w.status().to_vec())
        }
    }
}

fn exec_path() -> Check {
    r::putenv_list(b"path", &[b"/nowhere", b"/bin"]).map_err(|_| "putenv path failed")?;
    let s = run_child(b"targs", &[c"targs", c"via", c"path"])?;
    ensure(s == b"targs via path", "targs through $path")?;
    let s = run_child(b"/bin/targs", &[c"targs", c"rooted"])?;
    ensure(s == b"targs rooted", "targs by its full name")?;
    let s = run_child(b"nonesuch", &[c"nonesuch"])?;
    ensure(s == b"'/bin/nonesuch' file does not exist", "a command that is nowhere")?;
    r::remove(c"/env/path").map_err(|_| "remove failed")
}

fn notes() -> Check {
    let me = r::getpid().map_err(|_| "getpid failed")?;
    let mut buf = [0u8; 32];
    let fd = r::open(c"/dev/pid", READ).map_err(|_| "cannot open /dev/pid")?;
    let n = r::read(fd, &mut buf).map_err(|_| "read failed")?;
    r::close(fd).map_err(|_| "close failed")?;
    let want: u64 = core::str::from_utf8(&buf[..n])
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .ok_or("/dev/pid")?;
    ensure(me == want, "getpid")?;

    // A note to one process, then one to the group (which spares us).
    for whom in [Whom::Proc, Whom::Group] {
        let pid = match r::rfork(F::PROC) {
            Err(_) => return Err("rfork failed"),
            Ok(0) => {
                let _ = r::sleep(10_000);
                r::exits(Some(b"not noted"))
            }
            Ok(pid) => pid,
        };
        // Let it get to its sleep; a note before then ends it as well.
        let _ = r::sleep(20);
        let target = if whom == Whom::Proc { pid } else { me };
        r::postnote(whom, target, b"go away").map_err(|_| "postnote failed")?;
        let w = r::wait().map_err(|_| "wait failed")?;
        ensure(
            w.pid == pid && w.status() == b"go away",
            "the note did not end the child",
        )?;
    }
    ensure(r::postnote(Whom::Proc, 999_999, b"x").is_err(), "a note to nobody")
}

fn time() -> Check {
    let t = r::time::time();
    // The clock starts from the firmware's, so it is past 2025.
    ensure(t > 1_735_689_600, "the time is before 2025")?;
    let s = r::time::ctime(t);
    ensure(
        s.len() == 29 && s.ends_with('\n') && s[20..23] == *"GMT",
        "ctime with no zone",
    )?;
    r::putenv(b"timezone", b"EST -18000 EDT -14400\n").map_err(|_| "putenv failed")?;
    let tm = r::time::localtime(t);
    r::remove(c"/env/timezone").map_err(|_| "remove failed")?;
    ensure(tm.zone == "EST" && tm.tzoff == -18000, "the zone from /env/timezone")?;
    ensure(r::time::tm2sec(&tm) == t, "tm2sec of localtime")
}

fn random() -> Check {
    let mut a = [0u8; 32];
    let mut b = [0u8; 32];
    ensure(r::getrandom(&mut a).ok() == Some(32), "getrandom 1 failed")?;
    ensure(r::getrandom(&mut b).ok() == Some(32), "getrandom 2 failed")?;
    ensure(a != [0u8; 32] && b != [0u8; 32] && a != b, "getrandom duplicate/zero")?;

    let fd = r::open(c"/dev/random", READ).map_err(|_| "cannot open /dev/random")?;
    let mut c = [0u8; 32];
    let n = r::read(fd, &mut c).map_err(|_| "read /dev/random failed")?;
    let _ = r::close(fd);
    ensure(n == 32 && c != [0u8; 32] && c != a && c != b, "/dev/random invalid")
}

fn threads_and_dial() -> Check {
    use alloc::format;
    use alloc::sync::Arc;
    use r::thread::{Channel, Mutex, select_recv, spawn};

    // 1. Shared-memory RFMEM threads + Mutex + bounded Channel + select_recv.
    let counter = Arc::new(Mutex::new(0u64));
    let ch1: Channel<u32> = Channel::bounded(2);
    let ch2: Channel<u32> = Channel::unbounded();

    let c_clone = Arc::clone(&counter);
    let ch1_tx = ch1.clone();
    let t1 = spawn(move || {
        for i in 0..25u32 {
            *c_clone.lock() += 1;
            let _ = ch1_tx.send(i);
        }
        ch1_tx.close();
        111u64
    })
    .map_err(|_| "thread spawn t1 failed")?;

    let c_clone2 = Arc::clone(&counter);
    let ch2_tx = ch2.clone();
    let t2 = spawn(move || {
        for i in 0..25u32 {
            *c_clone2.lock() += 1;
            let _ = ch2_tx.send(100 + i);
        }
        ch2_tx.close();
        222u64
    })
    .map_err(|_| "thread spawn t2 failed")?;

    let mut received = 0usize;
    let mut sum = 0u32;
    while let Some((_, v)) = select_recv(&[&ch1, &ch2]) {
        received += 1;
        sum += v;
    }
    ensure(t1.join() == 111 && t2.join() == 222, "thread join values")?;
    ensure(*counter.lock() == 50, "mutex counter across RFMEM threads")?;
    // sum(0..25) = 300, sum(100..125) = 2800 -> 3100
    ensure(received == 50 && sum == 3100, "select_recv channel sum")?;

    // 2. Loopback TCP announce / listen / accept / dial across RFMEM threads.
    let listener = r::dial::announce("tcp!127.0.0.1!0").map_err(|_| "announce failed")?;
    let local = listener.local().map_err(|_| "listener local failed")?;
    let port = local.rsplit('!').next().ok_or("listener port parse")?;
    let dial_addr = format!("tcp!127.0.0.1!{port}");

    let client = spawn(move || -> Result<Vec<u8>, &'static str> {
        let conn = r::dial::dial(&dial_addr, None).map_err(|_| "dial failed")?;
        conn.write_all(b"hello plan r dial")
            .map_err(|_| "client write failed")?;
        let mut buf = [0u8; 64];
        let n = conn.read(&mut buf).map_err(|_| "client read failed")?;
        Ok(buf[..n].to_vec())
    })
    .map_err(|_| "spawn dial client failed")?;

    let srv_conn = listener.accept().map_err(|_| "listener accept failed")?;
    let mut buf = [0u8; 64];
    let n = srv_conn.read(&mut buf).map_err(|_| "server read failed")?;
    ensure(&buf[..n] == b"hello plan r dial", "server recv payload")?;
    srv_conn.write_all(b"echo ok").map_err(|_| "server write failed")?;
    drop(srv_conn);
    drop(listener);

    let reply = client.join()?;
    ensure(reply == b"echo ok", "client recv payload")
}

fn devcap() -> Check {
    let write_mode = r::OpenMode {
        access: r::Access::Write,
        flags: r::OpenFlags::empty(),
    };
    // Verify initial user is "eve" (hostowner).
    let u0 = r::read_all(c"/dev/user").map_err(|_| "read /dev/user failed")?;
    ensure(u0 == b"eve", "initial /dev/user is eve")?;

    let mut rand = [0u8; 24];
    let _ = r::getrandom(&mut rand);
    let (hash, cap_str) = auth::make_capability("eve", "alice", &rand);

    // Register capability hash in #¤/caphash as hostowner.
    let hfd = r::open(c"#¤/caphash", write_mode).map_err(|_| "open #¤/caphash failed")?;
    r::write(hfd, &hash).map_err(|_| "write #¤/caphash failed")?;
    let _ = r::close(hfd);

    // Fork a child so parent stays hostowner ("eve") for subsequent tests.
    match r::rfork(F::PROC | F::FDG) {
        Err(_) => return Err("rfork for devcap failed"),
        Ok(0) => {
            // 1. Tampered capability must be rejected.
            let ufd = r::open(c"#¤/capuse", write_mode).map_err(|_| "open #¤/capuse failed")?;
            let bad = alloc::format!("{cap_str}00");
            if r::write(ufd, bad.as_bytes()).is_ok() {
                r::exits(Some(b"tampered cap accepted"));
            }
            // 2. Valid capability switches /dev/user to "alice".
            if r::write(ufd, cap_str.as_bytes()).is_err() {
                r::exits(Some(b"valid capuse failed"));
            }
            let u1 = r::read_all(c"/dev/user").unwrap_or_default();
            if u1 != b"alice" {
                r::exits(Some(b"user did not become alice"));
            }
            // 3. Replaying the consumed capability must fail.
            if r::write(ufd, cap_str.as_bytes()).is_ok() {
                r::exits(Some(b"replayed cap accepted"));
            }
            let _ = r::close(ufd);
            // 4. Non-hostowner ("alice") must be denied opening #¤/caphash.
            if r::open(c"#¤/caphash", write_mode).is_ok() {
                r::exits(Some(b"non-hostowner opened caphash"));
            }
            r::exits(None)
        }
        Ok(pid) => {
            let w = r::wait().map_err(|_| "wait devcap child failed")?;
            ensure(w.pid == pid && w.status().is_empty(), "devcap child failed")?;
        }
    }
    // Parent must still be "eve".
    let u_after = r::read_all(c"/dev/user").map_err(|_| "read /dev/user after failed")?;
    ensure(u_after == b"eve", "parent /dev/user stayed eve")
}

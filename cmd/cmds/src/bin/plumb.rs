//! `plumb [-s src] [-d dst] [-t type] [-w wdir] [-a attr] data...`
//! or `plumb -r <port>`: send a message to `/mnt/plumb/send`, or read one
//! message from `/mnt/plumb/<port>`.

#![no_std]
#![no_main]
#![allow(clippy::result_large_err)]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

use plumb::{PlumbMsg, parse_attrs};

r::main!(run);

fn current_dir() -> String {
    let mut buf = [0u8; 512];
    if let Ok(c) = r::cstr(b".")
        && let Ok(fd) = r::open(
            &c,
            r::OpenMode {
                access: r::Access::Read,
                flags: r::OpenFlags::empty(),
            },
        )
    {
        let res = r::fd2path(fd, &mut buf)
            .ok()
            .and_then(|n| core::str::from_utf8(&buf[..n]).ok())
            .map(|s| String::from(s.trim_end_matches('\0')));
        let _ = r::close(fd);
        if let Some(p) = res {
            return p;
        }
    }
    String::from("/")
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut opts = r::Opts::new(args.iter());
    let mut src = String::from("plumb");
    let mut dst = String::new();
    let mut kind = String::from("text");
    let mut wdir = current_dir();
    let mut attrs: Vec<(String, String)> = Vec::new();
    let mut read_port: Option<String> = None;

    while let Some(opt) = opts.next() {
        match opt {
            'r' => {
                let v = opts.arg().ok_or("usage: plumb -r <port>")?;
                read_port = Some(String::from_utf8_lossy(v).into_owned());
            }
            's' => {
                let v = opts
                    .arg()
                    .ok_or("usage: plumb [-s src] [-d dst] [-t type] [-w wdir] [-a attr] data...")?;
                src = String::from_utf8_lossy(v).into_owned();
            }
            'd' => {
                let v = opts
                    .arg()
                    .ok_or("usage: plumb [-s src] [-d dst] [-t type] [-w wdir] [-a attr] data...")?;
                dst = String::from_utf8_lossy(v).into_owned();
            }
            't' => {
                let v = opts
                    .arg()
                    .ok_or("usage: plumb [-s src] [-d dst] [-t type] [-w wdir] [-a attr] data...")?;
                kind = String::from_utf8_lossy(v).into_owned();
            }
            'w' => {
                let v = opts
                    .arg()
                    .ok_or("usage: plumb [-s src] [-d dst] [-t type] [-w wdir] [-a attr] data...")?;
                wdir = String::from_utf8_lossy(v).into_owned();
            }
            'a' => {
                let v = opts
                    .arg()
                    .ok_or("usage: plumb [-s src] [-d dst] [-t type] [-w wdir] [-a attr] data...")?;
                let s = String::from_utf8_lossy(v);
                attrs.extend(parse_attrs(&s));
            }
            _ => return Err("usage: plumb [-s src] [-d dst] [-t type] [-w wdir] [-a attr] data..."),
        }
    }

    if let Some(port) = read_port {
        let fd = plumb::open_port(&port)?;
        let msg = plumb::recv(fd).ok_or("plumb port eof")?;
        let _ = r::close(fd);
        let addr = msg.attr("addr").unwrap_or("");
        r::println!("dst={} addr={} data={}", msg.dst, addr, msg.data_str());
        return Ok(());
    }

    let rest = opts.rest();
    if rest.is_empty() {
        r::eprintln!("usage: plumb [-s src] [-d dst] [-t type] [-w wdir] [-a attr] data...");
        return Err("usage");
    }

    let mut data = String::new();
    for (i, arg) in rest.iter().enumerate() {
        if i > 0 {
            data.push(' ');
        }
        data.push_str(&String::from_utf8_lossy(arg));
    }

    let msg = PlumbMsg {
        src,
        dst,
        wdir,
        kind,
        attrs,
        data: data.into_bytes(),
    };
    plumb::send(&msg)
}

//! `ndb/query`: query Plan R's network database (`ndb(6)`).
//!
//! Usage: `ndb/query [-f dbfile] [-a] attr value [rattr]`

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

use ndb::Database;

r::main!(run);

fn load_db(file: Option<&str>) -> Result<Database, &'static str> {
    let mut db = Database::new();
    let root_path = file.unwrap_or("/lib/ndb/local");
    let Ok(cpath) = r::cstr(root_path.as_bytes()) else {
        return Err("bad db path");
    };
    let bytes = r::read_all(&cpath).map_err(|_| "cannot read ndb file")?;
    let text = core::str::from_utf8(&bytes).map_err(|_| "non-utf8 ndb file")?;
    db.append(text);

    // Follow `database= file=...` entries when using the default file.
    if file.is_none() {
        let extra: Vec<String> = db
            .database_files()
            .into_iter()
            .filter(|&p| p != root_path)
            .map(String::from)
            .collect();
        for p in extra {
            if let Ok(cp) = r::cstr(p.as_bytes())
                && let Ok(b) = r::read_all(&cp)
                && let Ok(t) = core::str::from_utf8(&b)
            {
                db.append(t);
            }
        }
    }
    Ok(db)
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut opts = r::Opts::new(args.iter());
    let mut dbfile: Option<String> = None;
    let mut all = false;
    while let Some(opt) = opts.next() {
        match opt {
            'a' => all = true,
            'f' => {
                let v = opts.arg().ok_or("usage: ndb/query [-a] [-f db] attr value [rattr]")?;
                dbfile = Some(String::from_utf8_lossy(v).into_owned());
            }
            _ => return Err("usage: ndb/query [-a] [-f db] attr value [rattr]"),
        }
    }
    let rest: Vec<String> = opts
        .rest()
        .into_iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();
    if rest.len() < 2 || rest.len() > 3 {
        r::eprintln!("usage: ndb/query [-a] [-f db] attr value [rattr]");
        return Err("usage");
    }
    let attr = &rest[0];
    let val = &rest[1];
    let rattr = rest.get(2).map(String::as_str);

    let db = load_db(dbfile.as_deref())?;
    let mut found = false;
    for tuple in &db.tuples {
        if !tuple.matches(attr, val) {
            continue;
        }
        if let Some(ra) = rattr {
            for v in tuple.get_all(ra) {
                r::println!("{v}");
                found = true;
                if !all {
                    return Ok(());
                }
            }
        } else {
            let mut line = String::new();
            for (i, (k, v)) in tuple.pairs.iter().enumerate() {
                if i > 0 {
                    line.push(' ');
                }
                line.push_str(k);
                line.push('=');
                if v.contains(' ') || v.is_empty() {
                    line.push('\'');
                    line.push_str(v);
                    line.push('\'');
                } else {
                    line.push_str(v);
                }
            }
            r::println!("{line}");
            found = true;
            if !all {
                return Ok(());
            }
        }
    }
    if found { Ok(()) } else { Err("not found") }
}

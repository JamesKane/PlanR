//! `winwatch` — interactive `rio` window monitor (`winwatch(1)`).
//!
//! Usage: `winwatch [-e exclude_regex]`
//!
//! Polls `/mnt/wsys` and renders clickable labeled boxes for every open or
//! hidden `rio` window. B1 focuses/unhides the clicked window; B3 deletes it.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use draw::{COL_BLACK, COL_WHITE, Display, Font, Mouse, Point, Rectangle, parse_kbd_msg, parse_mouse_msg};
use r::thread::Channel;
use r::{Access, OpenFlags, OpenMode};
use regexp::{NSUBEXP, Reprog, Resub, regcomp, regexec};

const COL_BG: u32 = 0xEAFF_FFFF;
const COL_BOX_BG: u32 = 0xFFFF_EAFF;
const COL_BOX_CUR: u32 = 0x9EEE_EEFF;
const COL_BOX_HIDDEN: u32 = 0xDDDD_DDFF;
const COL_BOX_BORDER: u32 = 0x4488_88FF;

#[derive(Debug, Clone)]
struct WinEntry {
    id: u32,
    label: String,
    current: bool,
    hidden: bool,
    rect: Rectangle,
}

enum Event {
    Poll,
    Mouse(Mouse),
    Kbd(char),
}

fn read_small_file(path: &str) -> String {
    let Ok(c) = r::cstr(path.as_bytes()) else {
        return String::new();
    };
    let Ok(fd) = r::open(
        &c,
        OpenMode {
            access: Access::Read,
            flags: OpenFlags::empty(),
        },
    ) else {
        return String::new();
    };
    let mut buf = [0u8; 256];
    let n = r::read(fd, &mut buf).unwrap_or(0);
    let _ = r::close(fd);
    String::from_utf8_lossy(&buf[..n]).trim().into()
}

fn write_wctl(wsys: &str, id: u32, cmd: &str) {
    let path = format!("{wsys}/{id}/wctl");
    if let Ok(c) = r::cstr(path.as_bytes())
        && let Ok(fd) = r::open(
            &c,
            OpenMode {
                access: Access::Write,
                flags: OpenFlags::empty(),
            },
        )
    {
        let _ = r::write(fd, cmd.as_bytes());
        let _ = r::close(fd);
    }
}

fn scan_windows(wsys: &str, exclude: Option<&Reprog>) -> Vec<WinEntry> {
    let Ok(c) = r::cstr(wsys.as_bytes()) else {
        return Vec::new();
    };
    let Ok(fd) = r::open(
        &c,
        OpenMode {
            access: Access::Read,
            flags: OpenFlags::empty(),
        },
    ) else {
        return Vec::new();
    };
    let dirs = r::dirreadall(fd).unwrap_or_default();
    let _ = r::close(fd);

    let mut wins = Vec::new();
    for d in &dirs {
        let Ok(id) = d.as_dir().name.parse::<u32>() else {
            continue;
        };
        let label = read_small_file(&format!("{wsys}/{id}/label"));
        let display_label = if label.is_empty() { format!("win {id}") } else { label };
        if let Some(prog) = exclude {
            let mut m = [Resub::default(); NSUBEXP];
            if regexec(prog, display_label.as_bytes(), &mut m) != 0 {
                continue;
            }
        }
        let wctl = read_small_file(&format!("{wsys}/{id}/wctl"));
        let current = wctl.split_ascii_whitespace().any(|t| t == "current");
        let hidden = wctl.split_ascii_whitespace().any(|t| t == "hidden");
        wins.push(WinEntry {
            id,
            label: display_label,
            current,
            hidden,
            rect: Rectangle::ZERO,
        });
    }
    wins.sort_by_key(|w| w.id);
    wins
}

fn layout_and_draw(display: &mut Display, font: &mut Font, wins: &mut [WinEntry]) {
    let r = display.rect;
    let dst = display.window_id;
    display.fill_rect(dst, r, COL_BG);

    let pad = 4i32;
    let row_h = (font.height + 10).max(22);
    let mut y = r.min.y + pad;

    for w in wins.iter_mut() {
        if y + row_h > r.max.y {
            w.rect = Rectangle::ZERO;
            continue;
        }
        let box_r = Rectangle::new(r.min.x + pad, y, (r.max.x - pad).max(r.min.x + pad + 1), y + row_h);
        w.rect = box_r;
        let bg = if w.current {
            COL_BOX_CUR
        } else if w.hidden {
            COL_BOX_HIDDEN
        } else {
            COL_BOX_BG
        };
        display.fill_rect(dst, box_r, bg);
        display.border(dst, box_r, 1, COL_BOX_BORDER);
        let prefix = if w.hidden { "H " } else { "" };
        let text = format!("{prefix}{}", w.label);
        let ty = box_r.min.y + ((row_h - font.height) / 2).max(1);
        font.draw_string(display, dst, Point::new(box_r.min.x + 6, ty), COL_BLACK, box_r, &text);
        y += row_h + pad;
    }

    if wins.is_empty() {
        let box_r = r.inset(pad);
        display.fill_rect(dst, box_r, COL_WHITE);
        font.draw_string(
            display,
            dst,
            Point::new(box_r.min.x + 6, box_r.min.y + 6),
            COL_BLACK,
            box_r,
            "(no windows)",
        );
    }

    let _ = display.flush();
}

r::main!(run);

#[allow(clippy::too_many_lines)]
fn run(args: r::Args) -> Result<(), &'static str> {
    let mut exclude_pat: Option<String> = None;
    let mut opts = r::Opts::new(args.iter());
    while let Some(opt) = opts.next() {
        if opt == 'e'
            && let Some(a) = opts.arg()
        {
            exclude_pat = Some(String::from_utf8_lossy(a).into_owned());
        }
    }
    let exclude = exclude_pat.as_deref().and_then(|p| regcomp(p.as_bytes()).ok());

    if let Ok(cl) = r::cstr(b"/dev/label")
        && let Ok(lfd) = r::open(
            &cl,
            OpenMode {
                access: Access::Write,
                flags: OpenFlags::empty(),
            },
        )
    {
        let _ = r::write(lfd, b"winwatch");
        let _ = r::close(lfd);
    }

    let wsys = if r::cstr(b"/mnt/wsys").ok().and_then(|c| r::dirstat(&c).ok()).is_some() {
        "/mnt/wsys"
    } else {
        "/dev/wsys"
    };

    let mut display = Display::open_window()?;
    let mut font = Font::load_sans(&display, 11)?;
    let events: Arc<Channel<Event>> = Arc::new(Channel::bounded(32));

    // Poll every 500ms.
    {
        let tx = Arc::clone(&events);
        let _ = r::thread::spawn(move || {
            loop {
                let _ = tx.send(Event::Poll);
                let _ = r::sleep(500);
            }
        });
    }

    // Mouse reader.
    if let Ok(cm) = r::cstr(b"/dev/mouse")
        && let Ok(mfd) = r::open(
            &cm,
            OpenMode {
                access: Access::Read,
                flags: OpenFlags::empty(),
            },
        )
    {
        let tx = Arc::clone(&events);
        let _ = r::thread::spawn(move || {
            let mut buf = [0u8; 64];
            loop {
                match r::read(mfd, &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Some(m) = parse_mouse_msg(&buf[..n]) {
                            let _ = tx.send(Event::Mouse(m));
                        }
                    }
                }
            }
            let _ = r::close(mfd);
        });
    }

    // Keyboard reader ('q' or DEL exits).
    if let Ok(ck) = r::cstr(b"/dev/kbd")
        && let Ok(kfd) = r::open(
            &ck,
            OpenMode {
                access: Access::Read,
                flags: OpenFlags::empty(),
            },
        )
    {
        let tx = Arc::clone(&events);
        let _ = r::thread::spawn(move || {
            let mut buf = [0u8; 64];
            loop {
                match r::read(kfd, &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Some(ch) = parse_kbd_msg(&buf[..n]) {
                            let _ = tx.send(Event::Kbd(ch));
                        }
                    }
                }
            }
            let _ = r::close(kfd);
        });
    }

    let mut wins: Vec<WinEntry> = Vec::new();
    let mut last_buttons = 0u32;

    while let Some(ev) = events.recv() {
        match ev {
            Event::Poll => {
                wins = scan_windows(wsys, exclude.as_ref());
                layout_and_draw(&mut display, &mut font, &mut wins);
            }
            Event::Mouse(m) => {
                let pressed = m.buttons & !last_buttons;
                last_buttons = m.buttons;
                if pressed & 1 != 0 {
                    if let Some(w) = wins.iter().find(|w| m.xy.in_rect(w.rect)) {
                        write_wctl(wsys, w.id, "unhide");
                        write_wctl(wsys, w.id, "top");
                        write_wctl(wsys, w.id, "current");
                        wins = scan_windows(wsys, exclude.as_ref());
                        layout_and_draw(&mut display, &mut font, &mut wins);
                    }
                } else if pressed & 4 != 0
                    && let Some(w) = wins.iter().find(|w| m.xy.in_rect(w.rect))
                {
                    write_wctl(wsys, w.id, "delete");
                    wins = scan_windows(wsys, exclude.as_ref());
                    layout_and_draw(&mut display, &mut font, &mut wins);
                }
            }
            Event::Kbd(ch) => {
                if ch == 'q' || ch == '\x7f' {
                    break;
                }
            }
        }
    }
    Ok(())
}

//! `stats` — real-time graphical strip-chart monitor in a `rio` window (`stats(8)`).
//!
//! Usage: `stats [-lmni]`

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

const COL_GRAPH_BG: u32 = 0xFFFF_EAFF;
const COL_GRAPH_BORDER: u32 = 0x9999_4CFF;
const COL_BAR_LOAD: u32 = 0xCC33_33FF;
const COL_BAR_MEM: u32 = 0x3366_CCFF;
const COL_BAR_NET: u32 = 0x2288_44FF;
const COL_BAR_INT: u32 = 0xAA66_11FF;

const HISTORY_CAP: usize = 256;

#[derive(Debug, Clone, Copy)]
enum Metric {
    Procs,
    Uptime,
    Net,
    Ticks,
}

struct Graph {
    label: &'static str,
    metric: Metric,
    color: u32,
    samples: Vec<u32>,
    max_val: u32,
}

impl Graph {
    fn new(label: &'static str, metric: Metric, color: u32, max_val: u32) -> Self {
        Self {
            label,
            metric,
            color,
            samples: Vec::new(),
            max_val,
        }
    }

    fn push(&mut self, val: u32) {
        if self.samples.len() >= HISTORY_CAP {
            self.samples.remove(0);
        }
        self.samples.push(val);
        if val > self.max_val {
            self.max_val = val;
        }
    }
}

enum Event {
    Tick,
    Mouse(Mouse),
    Kbd(char),
}

fn read_text(path: &[u8]) -> Option<String> {
    let c = r::cstr(path).ok()?;
    let fd = r::open(
        &c,
        OpenMode {
            access: Access::Read,
            flags: OpenFlags::empty(),
        },
    )
    .ok()?;
    let mut buf = [0u8; 1024];
    let n = r::read(fd, &mut buf).unwrap_or(0);
    let _ = r::close(fd);
    Some(String::from_utf8_lossy(&buf[..n]).into_owned())
}

fn sample_proc_count() -> u32 {
    let Ok(c) = r::cstr(b"#p") else {
        return 1;
    };
    let Ok(fd) = r::open(
        &c,
        OpenMode {
            access: Access::Read,
            flags: OpenFlags::empty(),
        },
    ) else {
        return 1;
    };
    let count = r::dirreadall(fd).map_or(1, |v| u32::try_from(v.len()).unwrap_or(u32::MAX));
    let _ = r::close(fd);
    count
}

fn sample_time_ms() -> u64 {
    if let Some(s) = read_text(b"#c/time") {
        let mut it = s.split_ascii_whitespace();
        let _secs = it.next();
        if let Some(ns_str) = it.next()
            && let Ok(ns) = ns_str.parse::<u64>()
        {
            return ns / 1_000_000;
        }
    }
    0
}

fn sample_net_pkts() -> u32 {
    if let Some(s) = read_text(b"/net/ipifc/0/status") {
        // Count numeric fields in status as a simple activity proxy.
        let mut sum = 0u32;
        for tok in s.split_ascii_whitespace() {
            if let Ok(v) = tok.parse::<u32>() {
                sum = sum.wrapping_add(v);
            }
        }
        return sum % 1000;
    }
    0
}

fn draw_graphs(display: &mut Display, font: &mut Font, graphs: &[Graph]) {
    let r = display.rect;
    let dst = display.window_id;
    display.fill_rect(dst, r, COL_WHITE);
    if graphs.is_empty() {
        let _ = display.flush();
        return;
    }

    let n = i32::try_from(graphs.len()).unwrap_or(1).max(1);
    let band_h = (r.dy() / n).max(24);
    let label_h = font.height + 2;

    for (gi, g) in graphs.iter().enumerate() {
        let gi_i32 = i32::try_from(gi).unwrap_or(0);
        let y0 = r.min.y + gi_i32 * band_h;
        let y1 = if gi + 1 == graphs.len() {
            r.max.y
        } else {
            (y0 + band_h).min(r.max.y)
        };
        let band = Rectangle::new(r.min.x, y0, r.max.x, y1);
        display.fill_rect(dst, band, COL_GRAPH_BG);
        display.border(dst, band, 1, COL_GRAPH_BORDER);

        let cur = g.samples.last().copied().unwrap_or(0);
        let hdr = format!("{} ({cur})", g.label);
        font.draw_string(
            display,
            dst,
            Point::new(band.min.x + 4, band.min.y + 2),
            COL_BLACK,
            band,
            &hdr,
        );

        let plot = Rectangle::new(
            band.min.x + 2,
            (band.min.y + label_h + 2).min(band.max.y),
            (band.max.x - 2).max(band.min.x + 2),
            (band.max.y - 2).max(band.min.y + label_h + 2),
        );
        let plot_w = plot.dx().max(1);
        let plot_h = plot.dy().max(1);
        let bar_w = 3i32;
        let max_bars = usize::try_from((plot_w / bar_w).max(1)).unwrap_or(1);
        let start = g.samples.len().saturating_sub(max_bars);
        let scale_max = g.max_val.max(1);

        for (i, &val) in g.samples[start..].iter().enumerate() {
            let i_i32 = i32::try_from(i).unwrap_or(0);
            let bx0 = plot.min.x + i_i32 * bar_w;
            let bx1 = (bx0 + bar_w - 1).min(plot.max.x);
            let h_u64 = u64::from(val) * u64::try_from(plot_h).unwrap_or(1) / u64::from(scale_max);
            let h = i32::try_from(h_u64).unwrap_or(plot_h).clamp(1, plot_h);
            let bar = Rectangle::new(bx0, plot.max.y - h, bx1, plot.max.y);
            display.fill_rect(dst, bar, g.color);
        }
    }

    let _ = display.flush();
}

r::main!(run);

#[allow(clippy::too_many_lines)]
fn run(args: r::Args) -> Result<(), &'static str> {
    let mut show_l = false;
    let mut show_m = false;
    let mut show_n = false;
    let mut show_i = false;
    let mut opts = r::Opts::new(args.iter());
    while let Some(opt) = opts.next() {
        match opt {
            'l' => show_l = true,
            'm' => show_m = true,
            'n' => show_n = true,
            'i' => show_i = true,
            _ => {}
        }
    }
    if !show_l && !show_m && !show_n && !show_i {
        show_l = true;
        show_m = true;
    }

    if let Ok(cl) = r::cstr(b"/dev/label")
        && let Ok(lfd) = r::open(
            &cl,
            OpenMode {
                access: Access::Write,
                flags: OpenFlags::empty(),
            },
        )
    {
        let _ = r::write(lfd, b"stats");
        let _ = r::close(lfd);
    }

    let mut display = Display::open_window()?;
    let mut font = Font::load_sans(&display, 10)?;

    let mut graphs = Vec::new();
    if show_l {
        graphs.push(Graph::new("procs", Metric::Procs, COL_BAR_LOAD, 16));
    }
    if show_m {
        graphs.push(Graph::new("uptime s", Metric::Uptime, COL_BAR_MEM, 60));
    }
    if show_n {
        graphs.push(Graph::new("net", Metric::Net, COL_BAR_NET, 32));
    }
    if show_i {
        graphs.push(Graph::new("dt ms", Metric::Ticks, COL_BAR_INT, 1500));
    }

    let events: Arc<Channel<Event>> = Arc::new(Channel::bounded(32));

    // Periodic 1s sampler.
    {
        let tx = Arc::clone(&events);
        let _ = r::thread::spawn(move || {
            loop {
                let _ = tx.send(Event::Tick);
                let _ = r::sleep(1000);
            }
        });
    }

    // Mouse listener (exit on B3 click).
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

    // Keyboard listener ('q' or DEL exits).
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

    let mut last_ms = sample_time_ms();

    while let Some(ev) = events.recv() {
        match ev {
            Event::Tick => {
                let now_ms = sample_time_ms();
                let dt = u32::try_from(now_ms.saturating_sub(last_ms)).unwrap_or(1000);
                last_ms = now_ms;
                let procs = sample_proc_count();
                let net = sample_net_pkts();
                let secs = u32::try_from(now_ms / 1000).unwrap_or(u32::MAX);
                for g in &mut graphs {
                    let v = match g.metric {
                        Metric::Procs => procs,
                        Metric::Uptime => secs,
                        Metric::Net => net,
                        Metric::Ticks => dt,
                    };
                    g.push(v);
                }
                draw_graphs(&mut display, &mut font, &graphs);
            }
            Event::Mouse(m) => {
                if m.buttons & 4 != 0 {
                    break;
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

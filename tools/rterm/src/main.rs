//! `rterm`: Plan R's host-zone `drawterm`-equivalent client (Linux/macOS).
//!
//! Zero crates.io dependencies (ADR 0001 / ADR 0006); shares `lib/sec`,
//! `lib/auth`, and `lib/9p` directly with Plan R.
//!
//! Connects over TCP to a Plan R `cpu -R` server (default port `17019`),
//! authenticates via ADR 0012 `p9r1` X25519 PAKE, upgrades to TLS 1.3
//! external-PSK (`psk_dhe_ke`), exports a local host directory over 9P2000
//! so Plan R mounts it at `/mnt/term`, and bridges terminal I/O.
//!
//! Usage:
//!   `rterm [-h host[:port]] [-u user] [-p pass] [-D dom] [-e export_dir] [--gui | --headless-gui out.png] [--size WxH] [-c cmd]`

#![forbid(unsafe_code)]

mod devgui;
mod x11;

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use abi::{DMDIR, QTDIR, QTFILE, Qid};
use auth::rcpu::{self, CHAN_9P_C2S, CHAN_9P_S2C, CHAN_EXIT, CHAN_STDIN, CHAN_STDOUT};
use auth::{AuthIo, derive_user_key, p9r1_direct_client};
use devgui::{GuiNode, GuiState};
use ninep::srv::{Fs, Result as SrvResult, Srv, Stat};
use sec::tls::{ClientConfig, TlsIo, TlsStream};

// ---------------------------------------------------------------------------
// Host entropy & stream adapters
// ---------------------------------------------------------------------------

fn fill_host_random(buf: &mut [u8]) -> Result<(), String> {
    let mut f = File::open("/dev/urandom").map_err(|e| format!("open /dev/urandom: {e}"))?;
    f.read_exact(buf).map_err(|e| format!("read /dev/urandom: {e}"))
}

struct StdNetIo(TcpStream);

impl AuthIo for StdNetIo {
    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), &'static str> {
        self.0.read_exact(buf).map_err(|_| "tcp read eof")
    }

    fn write_all(&mut self, buf: &[u8]) -> Result<(), &'static str> {
        self.0.write_all(buf).map_err(|_| "tcp write failed")
    }
}

impl TlsIo for StdNetIo {
    fn read_bytes(&mut self, buf: &mut [u8]) -> Result<usize, &'static str> {
        self.0.read(buf).map_err(|_| "tcp read failed")
    }

    fn write_bytes(&mut self, buf: &[u8]) -> Result<usize, &'static str> {
        self.0.write(buf).map_err(|_| "tcp write failed")
    }
}

/// Bridges `&mut TlsStream<T>` to `auth::AuthIo` for `rcpu::read_frame`/`write_frame`.
struct TlsAuthIo<'a, T: TlsIo>(&'a mut TlsStream<T>);

impl<T: TlsIo> AuthIo for TlsAuthIo<'_, T> {
    fn read_exact(&mut self, mut buf: &mut [u8]) -> Result<(), &'static str> {
        while !buf.is_empty() {
            let n = self.0.read(buf)?;
            if n == 0 {
                return Err("tls eof");
            }
            buf = &mut buf[n..];
        }
        Ok(())
    }

    fn write_all(&mut self, buf: &[u8]) -> Result<(), &'static str> {
        self.0.write_all(buf)
    }
}

// ---------------------------------------------------------------------------
// Host directory -> 9P2000 Fs server (mounted as `/mnt/term` inside Plan R)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct HostFile {
    rel: PathBuf,
    gui_node: Option<GuiNode>,
    qid: Qid,
    handle: std::cell::Cell<u64>,
}

struct HostOpen {
    file: Option<File>,
    entries: Option<Vec<Stat>>,
}

struct HostFs {
    root: Option<PathBuf>,
    gui: Option<Arc<Mutex<GuiState>>>,
    next_qid: u64,
    qid_map: BTreeMap<PathBuf, u64>,
    next_handle: u64,
    opens: BTreeMap<u64, HostOpen>,
}

impl HostFs {
    fn new(root: Option<PathBuf>, gui: Option<Arc<Mutex<GuiState>>>) -> Self {
        let mut qid_map = BTreeMap::new();
        qid_map.insert(PathBuf::new(), 1);
        Self {
            root,
            gui,
            next_qid: 2,
            qid_map,
            next_handle: 1,
            opens: BTreeMap::new(),
        }
    }

    fn full_path(&self, rel: &Path) -> Option<PathBuf> {
        let root = self.root.as_ref()?;
        if rel.as_os_str().is_empty() {
            Some(root.clone())
        } else {
            Some(root.join(rel))
        }
    }

    fn qid_for(&mut self, rel: &Path, is_dir: bool) -> Qid {
        let path_id = if let Some(&id) = self.qid_map.get(rel) {
            id
        } else {
            let id = self.next_qid;
            self.next_qid += 1;
            self.qid_map.insert(rel.to_path_buf(), id);
            id
        };
        Qid {
            path: path_id,
            vers: 0,
            ty: if is_dir { QTDIR } else { QTFILE },
        }
    }

    fn stat_rel(&mut self, rel: &Path) -> SrvResult<Stat> {
        let Some(full) = self.full_path(rel) else {
            if rel.as_os_str().is_empty() {
                let qid = self.qid_for(rel, true);
                return Ok(Stat {
                    qid,
                    mode: DMDIR | 0o555,
                    atime: 0,
                    mtime: 0,
                    length: 0,
                    name: String::from("/"),
                    uid: String::from("host"),
                    gid: String::from("host"),
                    muid: String::from("host"),
                });
            }
            return Err("file does not exist".into());
        };
        let meta = fs::metadata(&full).map_err(|_| "file does not exist")?;
        let is_dir = meta.is_dir();
        let qid = self.qid_for(rel, is_dir);
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| u32::try_from(d.as_secs()).unwrap_or(u32::MAX));
        let name = rel.file_name().and_then(|n| n.to_str()).unwrap_or("/").to_string();
        let mode = if is_dir { DMDIR | 0o755 } else { 0o644 };
        let length = if is_dir { 0 } else { meta.len() };
        Ok(Stat {
            qid,
            mode,
            atime: mtime,
            mtime,
            length,
            name,
            uid: String::from("host"),
            gid: String::from("host"),
            muid: String::from("host"),
        })
    }
}

impl Fs for HostFs {
    type File = HostFile;

    fn attach(&mut self, _uname: &str, _aname: &str) -> SrvResult<Self::File> {
        let st = self.stat_rel(Path::new(""))?;
        Ok(HostFile {
            rel: PathBuf::new(),
            gui_node: None,
            qid: st.qid,
            handle: std::cell::Cell::new(0),
        })
    }

    fn qid(&self, f: &Self::File) -> Qid {
        f.qid
    }

    fn walk(&mut self, dir: &Self::File, name: &str, _uname: &str) -> SrvResult<Self::File> {
        if name.contains('/') || name.contains('\\') {
            return Err("illegal name".into());
        }
        if let Some(gnode) = dir.gui_node {
            let gui = self.gui.as_ref().ok_or("no gui")?;
            let next_opt = gui.lock().unwrap().walk(gnode, name)?;
            return if let Some(next_node) = next_opt {
                Ok(HostFile {
                    rel: PathBuf::new(),
                    gui_node: Some(next_node),
                    qid: next_node.qid(),
                    handle: std::cell::Cell::new(0),
                })
            } else {
                let st = self.stat_rel(Path::new(""))?;
                Ok(HostFile {
                    rel: PathBuf::new(),
                    gui_node: None,
                    qid: st.qid,
                    handle: std::cell::Cell::new(0),
                })
            };
        }
        // Overlay virtual `dev` at the root when GUI/headless mode is enabled.
        if dir.rel.as_os_str().is_empty() && name == "dev" && self.gui.is_some() {
            return Ok(HostFile {
                rel: PathBuf::new(),
                gui_node: Some(GuiNode::DevDir),
                qid: GuiNode::DevDir.qid(),
                handle: std::cell::Cell::new(0),
            });
        }
        let next = if name == ".." {
            dir.rel.parent().map_or_else(PathBuf::new, Path::to_path_buf)
        } else if name == "." {
            dir.rel.clone()
        } else {
            dir.rel.join(name)
        };
        let st = self.stat_rel(&next)?;
        Ok(HostFile {
            rel: next,
            gui_node: None,
            qid: st.qid,
            handle: std::cell::Cell::new(0),
        })
    }

    fn open(&mut self, f: &Self::File, mode: u8, _uname: &str) -> SrvResult<()> {
        let h = self.next_handle;
        self.next_handle += 1;
        f.handle.set(h);
        if let Some(gnode) = f.gui_node {
            let gui = self.gui.as_ref().ok_or("no gui")?;
            gui.lock().unwrap().open(gnode, h)?;
            self.opens.insert(
                h,
                HostOpen {
                    file: None,
                    entries: None,
                },
            );
            return Ok(());
        }
        if f.qid.is_dir() {
            self.opens.insert(
                h,
                HostOpen {
                    file: None,
                    entries: None,
                },
            );
            return Ok(());
        }
        let full = self.full_path(&f.rel).ok_or("file does not exist")?;
        let mut oo = OpenOptions::new();
        match mode & 3 {
            1 => {
                oo.write(true);
            }
            2 => {
                oo.read(true).write(true);
            }
            _ => {
                oo.read(true);
            }
        }
        if mode & ninep::OTRUNC != 0 {
            oo.truncate(true);
        }
        let file = oo.open(&full).map_err(|_| "permission denied")?;
        self.opens.insert(
            h,
            HostOpen {
                file: Some(file),
                entries: None,
            },
        );
        Ok(())
    }

    fn create(&mut self, dir: &Self::File, name: &str, perm: u32, mode: u8, _uname: &str) -> SrvResult<Self::File> {
        if dir.gui_node.is_some() {
            return Err("cannot create in virtual /dev".into());
        }
        if name.contains('/') || name == "." || name == ".." {
            return Err("illegal name".into());
        }
        let next = dir.rel.join(name);
        let full = self.full_path(&next).ok_or("read-only root")?;
        let h = self.next_handle;
        self.next_handle += 1;
        if perm & DMDIR != 0 {
            fs::create_dir(&full).map_err(|_| "mkdir failed")?;
            let st = self.stat_rel(&next)?;
            self.opens.insert(
                h,
                HostOpen {
                    file: None,
                    entries: None,
                },
            );
            return Ok(HostFile {
                rel: next,
                gui_node: None,
                qid: st.qid,
                handle: std::cell::Cell::new(h),
            });
        }
        let mut oo = OpenOptions::new();
        oo.create(true).truncate(true).write(true);
        if matches!(mode & 3, 0 | 2) {
            oo.read(true);
        }
        let file = oo.open(&full).map_err(|_| "create failed")?;
        let st = self.stat_rel(&next)?;
        self.opens.insert(
            h,
            HostOpen {
                file: Some(file),
                entries: None,
            },
        );
        Ok(HostFile {
            rel: next,
            gui_node: None,
            qid: st.qid,
            handle: std::cell::Cell::new(h),
        })
    }

    fn read(&mut self, f: &Self::File, offset: u64, buf: &mut [u8]) -> SrvResult<usize> {
        if let Some(gnode) = f.gui_node {
            let gui = self.gui.as_ref().ok_or("no gui")?;
            return gui.lock().unwrap().read(gnode, f.handle.get(), offset, buf);
        }
        let Some(open) = self.opens.get_mut(&f.handle.get()) else {
            return Err("fid not open".into());
        };
        let Some(file) = open.file.as_mut() else {
            return Err("is a directory".into());
        };
        file.seek(SeekFrom::Start(offset)).map_err(|_| "seek failed")?;
        file.read(buf).map_err(|_| "read failed".into())
    }

    fn dirent(&mut self, dir: &Self::File, index: usize) -> Option<Stat> {
        let h = dir.handle.get();
        let need_load = self.opens.get(&h)?.entries.is_none() || index == 0;
        if need_load {
            let stats = if let Some(gnode) = dir.gui_node {
                self.gui.as_ref()?.lock().unwrap().dirents(gnode)
            } else {
                let mut stats = Vec::new();
                if let Some(full) = self.full_path(&dir.rel)
                    && let Ok(rd) = fs::read_dir(&full)
                {
                    let mut names: Vec<String> = rd.filter_map(|e| e.ok()?.file_name().into_string().ok()).collect();
                    names.sort();
                    for n in names {
                        if dir.rel.as_os_str().is_empty() && n == "dev" && self.gui.is_some() {
                            continue;
                        }
                        if let Ok(st) = self.stat_rel(&dir.rel.join(&n)) {
                            stats.push(st);
                        }
                    }
                }
                if dir.rel.as_os_str().is_empty() && self.gui.is_some() {
                    stats.push(GuiNode::DevDir.stat());
                }
                stats
            };
            if let Some(open) = self.opens.get_mut(&h) {
                open.entries = Some(stats);
            }
        }
        self.opens.get(&h)?.entries.as_ref()?.get(index).cloned()
    }

    fn write(&mut self, f: &Self::File, offset: u64, data: &[u8], _uname: &str) -> SrvResult<usize> {
        if let Some(gnode) = f.gui_node {
            let gui = self.gui.as_ref().ok_or("no gui")?;
            return gui.lock().unwrap().write(gnode, f.handle.get(), data);
        }
        let Some(open) = self.opens.get_mut(&f.handle.get()) else {
            return Err("fid not open".into());
        };
        let Some(file) = open.file.as_mut() else {
            return Err("is a directory".into());
        };
        file.seek(SeekFrom::Start(offset)).map_err(|_| "seek failed")?;
        file.write(data).map_err(|_| "write failed".into())
    }

    fn stat(&mut self, f: &Self::File) -> SrvResult<Stat> {
        if let Some(gnode) = f.gui_node {
            return Ok(gnode.stat());
        }
        self.stat_rel(&f.rel)
    }

    fn remove(&mut self, f: &Self::File, _uname: &str) -> SrvResult<()> {
        if f.gui_node.is_some() {
            return Err("permission denied".into());
        }
        let full = self.full_path(&f.rel).ok_or("permission denied")?;
        if f.qid.is_dir() {
            fs::remove_dir(&full).map_err(|_| "rmdir failed".into())
        } else {
            fs::remove_file(&full).map_err(|_| "remove failed".into())
        }
    }

    fn clunk(&mut self, f: &Self::File, _mode: Option<u8>) {
        let h = f.handle.get();
        if let Some(gnode) = f.gui_node
            && let Some(gui) = self.gui.as_ref()
        {
            gui.lock().unwrap().clunk(gnode, h);
        }
        if h != 0 {
            self.opens.remove(&h);
        }
    }
}

// ---------------------------------------------------------------------------
// rterm session runner
// ---------------------------------------------------------------------------

struct Config {
    host: String,
    user: String,
    pass: String,
    dom: String,
    export_dir: Option<PathBuf>,
    cmd: Option<String>,
    gui: bool,
    headless_png: Option<PathBuf>,
    width: i32,
    height: i32,
}

fn read_tls_line<T: TlsIo>(tls: &mut TlsStream<T>) -> Result<String, &'static str> {
    let mut out = Vec::new();
    let mut b = [0u8; 1];
    while out.len() < 1024 {
        let n = tls.read(&mut b)?;
        if n == 0 || b[0] == b'\n' {
            break;
        }
        out.push(b[0]);
    }
    String::from_utf8(out).map_err(|_| "rterm: non-utf8 server line")
}

#[allow(clippy::too_many_lines)]
fn run_session(cfg: &Config, stdout: &mut dyn Write) -> Result<Vec<u8>, String> {
    let addr = if cfg.host.contains(':') {
        cfg.host.clone()
    } else {
        format!("{}:17019", cfg.host)
    };
    let sock = TcpStream::connect(&addr).map_err(|e| format!("rterm: connect {addr}: {e}"))?;

    let k_u = derive_user_key(cfg.pass.as_bytes(), &cfg.dom, &cfg.user);
    let mut ent_auth = [0u8; 60];
    let mut ent_tls = [0u8; 96];
    fill_host_random(&mut ent_auth)?;
    fill_host_random(&mut ent_tls)?;

    let mut net_io = StdNetIo(sock);
    let ai = p9r1_direct_client(&mut net_io, &cfg.dom, &cfg.user, "rcpu", &k_u, &ent_auth)
        .map_err(|e| format!("rterm: p9r1 auth failed: {e}"))?;

    let tls_cfg = ClientConfig {
        psk: Some((b"p9r1-rcpu".to_vec(), ai.secret.to_vec())),
        ..ClientConfig::default()
    };
    let mut tls =
        TlsStream::connect(net_io, &tls_cfg, &ent_tls).map_err(|e| format!("rterm: TLS 1.3 handshake failed: {e}"))?;

    let gui_enabled = cfg.gui || cfg.headless_png.is_some();
    let gui_state = if gui_enabled {
        Some(Arc::new(Mutex::new(GuiState::new(cfg.width, cfg.height, cfg.gui)?)))
    } else {
        None
    };

    let export_flag = u8::from(cfg.export_dir.is_some() || gui_enabled);
    let cmd_s = cfg.cmd.as_deref().unwrap_or("");
    let hdr = format!("RCPU1 {export_flag} {cmd_s}\n");
    tls.write_all(hdr.as_bytes())
        .map_err(|e| format!("rterm: write header: {e}"))?;
    let ack = read_tls_line(&mut tls).map_err(|e| format!("rterm: read ack: {e}"))?;
    if !ack.starts_with("OK") {
        return Err(format!("rterm: server rejected session: {ack}"));
    }

    // Send stdin EOF immediately for non-interactive `-c cmd`, or bridge stdin in a thread.
    let tls_arc = Arc::new(Mutex::new(tls));
    if cfg.cmd.is_some() {
        let mut guard = tls_arc.lock().unwrap();
        let _ = rcpu::write_frame(&mut TlsAuthIo(&mut *guard), CHAN_STDIN, &[]);
    } else {
        // For interactive mode, read host stdin line-by-line on a background thread.
        // Note: `TlsStream` holds both tx and rx; for non-blocking interactive use
        // we lock briefly per write.
        let tls_in = Arc::clone(&tls_arc);
        std::thread::spawn(move || {
            let mut stdin = io::stdin();
            let mut buf = [0u8; 4096];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => {
                        let mut g = tls_in.lock().unwrap();
                        let _ = rcpu::write_frame(&mut TlsAuthIo(&mut *g), CHAN_STDIN, &[]);
                        break;
                    }
                    Ok(n) => {
                        let mut g = tls_in.lock().unwrap();
                        if rcpu::write_frame(&mut TlsAuthIo(&mut *g), CHAN_STDIN, &buf[..n]).is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }

    let mut srv = if cfg.export_dir.is_some() || gui_state.is_some() {
        Some(Srv::new(HostFs::new(cfg.export_dir.clone(), gui_state.clone()), 32_768))
    } else {
        None
    };
    let mut reply_buf = vec![0u8; 32_768];
    let mut exit_status = Vec::new();

    loop {
        let frame = {
            let mut g = tls_arc.lock().unwrap();
            rcpu::read_frame(&mut TlsAuthIo(&mut *g))
        };
        let Ok((chan, payload)) = frame else {
            break;
        };
        match chan {
            CHAN_STDOUT => {
                let _ = stdout.write_all(&payload);
                let _ = stdout.flush();
            }
            CHAN_9P_C2S => {
                if let Some(s) = srv.as_mut()
                    && let Ok(n) = s.handle(&payload, &mut reply_buf)
                {
                    let mut g = tls_arc.lock().unwrap();
                    if rcpu::write_frame(&mut TlsAuthIo(&mut *g), CHAN_9P_S2C, &reply_buf[..n]).is_err() {
                        break;
                    }
                }
            }
            CHAN_EXIT => {
                exit_status = payload;
                break;
            }
            _ => {}
        }
    }

    if let (Some(png_path), Some(gs)) = (cfg.headless_png.as_ref(), gui_state.as_ref()) {
        gs.lock().unwrap().save_png(png_path)?;
    }

    let mut g = tls_arc.lock().unwrap();
    let _ = g.close_notify();
    Ok(exit_status)
}

fn parse_size(s: &str) -> Result<(i32, i32), String> {
    let (w, h) = s
        .split_once('x')
        .or_else(|| s.split_once('X'))
        .ok_or_else(|| format!("bad --size {s:?} (expected WxH)"))?;
    let w: i32 = w.parse().map_err(|_| format!("bad width in {s:?}"))?;
    let h: i32 = h.parse().map_err(|_| format!("bad height in {s:?}"))?;
    if w < 64 || h < 64 || w > 8192 || h > 8192 {
        return Err(format!("size {w}x{h} out of range"));
    }
    Ok((w, h))
}

fn parse_args() -> Result<Config, String> {
    let mut args = std::env::args().skip(1);
    let mut cfg = Config {
        host: String::from("127.0.0.1:17019"),
        user: String::from("eve"),
        pass: String::from("planr"),
        dom: String::from("planr.local"),
        export_dir: None,
        cmd: None,
        gui: false,
        headless_png: None,
        width: 1024,
        height: 768,
    };
    while let Some(a) = args.next() {
        match a.as_str() {
            "-h" | "--host" => cfg.host = args.next().ok_or("-h requires host[:port]")?,
            "-u" | "--user" => cfg.user = args.next().ok_or("-u requires user")?,
            "-p" | "--pass" => cfg.pass = args.next().ok_or("-p requires password")?,
            "-D" | "--dom" => cfg.dom = args.next().ok_or("-D requires authdom")?,
            "-e" | "--export" => cfg.export_dir = Some(PathBuf::from(args.next().ok_or("-e requires dir")?)),
            "-c" | "--cmd" => cfg.cmd = Some(args.next().ok_or("-c requires command")?),
            "--gui" => cfg.gui = true,
            "--headless-gui" => {
                cfg.headless_png = Some(PathBuf::from(args.next().ok_or("--headless-gui requires out.png")?));
            }
            "--size" => {
                let s = args.next().ok_or("--size requires WxH")?;
                let (w, h) = parse_size(&s)?;
                cfg.width = w;
                cfg.height = h;
            }
            "--help" => {
                println!(
                    "usage: rterm [-h host[:port]] [-u user] [-p pass] [-D dom] [-e export_dir] [--gui | --headless-gui out.png] [--size WxH] [-c cmd]"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown option {other:?}")),
        }
    }
    Ok(cfg)
}

fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("rterm: {e}");
            std::process::exit(2);
        }
    };
    let mut out = io::stdout();
    match run_session(&cfg, &mut out) {
        Ok(status) if status.is_empty() => {}
        Ok(status) => {
            eprintln!("rterm: remote exited: {}", String::from_utf8_lossy(&status));
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread;

    use super::*;
    use auth::p9r1_direct_server;
    use ninep::{NOFID, OREAD, Rmsg, Tmsg};
    use sec::tls::ServerConfig;

    #[test]
    fn rterm_p9r1_tls13_and_9p_host_export_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("planr-rterm-test-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("hello.txt"), b"from-linux-host\n").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let k_u = derive_user_key(b"testpass", "planr.local", "alice");

        let srv_thread = thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let mut io = StdNetIo(sock);
            let ent_a = [0x11u8; 60];
            let ent_t = [0x22u8; 64];
            let ai = p9r1_direct_server(&mut io, "rcpu", &ent_a, |_d, u| {
                assert_eq!(u, "alice");
                Ok(k_u)
            })
            .unwrap();
            let scfg = ServerConfig {
                cert_chain_der: Vec::new(),
                signing_key: None,
                psk: Some((b"p9r1-rcpu".to_vec(), ai.secret.to_vec())),
                alpn: Vec::new(),
            };
            let mut tls = TlsStream::accept(io, &scfg, &ent_t).unwrap();
            let hdr = read_tls_line(&mut tls).unwrap();
            assert_eq!(hdr, "RCPU1 1 read-host");
            tls.write_all(b"OK\n").unwrap();

            // Send 9P2000 Tversion -> Tattach -> Twalk("hello.txt") -> Topen -> Tread!
            let mut tbuf = vec![0u8; 8192];
            let mut rpc = |tls: &mut TlsStream<StdNetIo>, msg: &Tmsg<'_>| -> Vec<u8> {
                let n = msg.encode(1, &mut tbuf).unwrap();
                rcpu::write_frame(&mut TlsAuthIo(tls), CHAN_9P_C2S, &tbuf[..n]).unwrap();
                loop {
                    let (c, p) = rcpu::read_frame(&mut TlsAuthIo(tls)).unwrap();
                    if c == CHAN_9P_S2C {
                        return p;
                    }
                }
            };
            let _ = rpc(
                &mut tls,
                &Tmsg::Version {
                    msize: 8192,
                    version: ninep::VERSION,
                },
            );
            let _ = rpc(
                &mut tls,
                &Tmsg::Attach {
                    fid: 1,
                    afid: NOFID,
                    uname: "alice",
                    aname: "",
                },
            );
            let _ = rpc(
                &mut tls,
                &Tmsg::Walk {
                    fid: 1,
                    newfid: 2,
                    wnames: ninep::Elems::new(&["hello.txt"]).unwrap(),
                },
            );
            let _ = rpc(&mut tls, &Tmsg::Open { fid: 2, mode: OREAD });
            let r_raw = rpc(
                &mut tls,
                &Tmsg::Read {
                    fid: 2,
                    offset: 0,
                    count: 64,
                },
            );
            let (_, Rmsg::Read { data }) = Rmsg::decode(&r_raw).unwrap() else {
                panic!("expected Rread");
            };
            rcpu::write_frame(&mut TlsAuthIo(&mut tls), CHAN_STDOUT, data).unwrap();
            rcpu::write_frame(&mut TlsAuthIo(&mut tls), CHAN_EXIT, &[]).unwrap();
            let _ = tls.close_notify();
        });

        let cfg = Config {
            host: addr.to_string(),
            user: String::from("alice"),
            pass: String::from("testpass"),
            dom: String::from("planr.local"),
            export_dir: Some(tmp.clone()),
            cmd: Some(String::from("read-host")),
            gui: false,
            headless_png: None,
            width: 1024,
            height: 768,
        };
        let mut captured = Vec::new();
        let exit = run_session(&cfg, &mut captured).expect("rterm run_session");
        srv_thread.join().unwrap();
        assert_eq!(exit, b"");
        assert_eq!(captured, b"from-linux-host\n");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn rterm_headless_gui_remote_draw_png() {
        use memdraw::{Chan, DrawMsg, Point, Rectangle, Refresh, decode_png, encode_msg};
        use ninep::ORDWR;

        let png_out = std::env::temp_dir().join(format!("planr-rterm-gui-{}.png", std::process::id()));
        let _ = fs::remove_file(&png_out);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let k_u = derive_user_key(b"testpass", "planr.local", "alice");

        let srv_thread = thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let mut io = StdNetIo(sock);
            let ent_a = [0x33u8; 60];
            let ent_t = [0x44u8; 64];
            let ai = p9r1_direct_server(&mut io, "rcpu", &ent_a, |_d, _u| Ok(k_u)).unwrap();
            let scfg = ServerConfig {
                cert_chain_der: Vec::new(),
                signing_key: None,
                psk: Some((b"p9r1-rcpu".to_vec(), ai.secret.to_vec())),
                alpn: Vec::new(),
            };
            let mut tls = TlsStream::accept(io, &scfg, &ent_t).unwrap();
            let hdr = read_tls_line(&mut tls).unwrap();
            assert_eq!(hdr, "RCPU1 1 draw-test");
            tls.write_all(b"OK\n").unwrap();

            let mut tbuf = vec![0u8; 8192];
            let mut rpc = |tls: &mut TlsStream<StdNetIo>, msg: &Tmsg<'_>| -> Vec<u8> {
                let n = msg.encode(1, &mut tbuf).unwrap();
                rcpu::write_frame(&mut TlsAuthIo(tls), CHAN_9P_C2S, &tbuf[..n]).unwrap();
                loop {
                    let (c, p) = rcpu::read_frame(&mut TlsAuthIo(tls)).unwrap();
                    if c == CHAN_9P_S2C {
                        return p;
                    }
                }
            };

            let _ = rpc(
                &mut tls,
                &Tmsg::Version {
                    msize: 8192,
                    version: ninep::VERSION,
                },
            );
            let _ = rpc(
                &mut tls,
                &Tmsg::Attach {
                    fid: 1,
                    afid: NOFID,
                    uname: "alice",
                    aname: "",
                },
            );
            // Open /dev/draw/new to create client 1.
            let _ = rpc(
                &mut tls,
                &Tmsg::Walk {
                    fid: 1,
                    newfid: 2,
                    wnames: ninep::Elems::new(&["dev", "draw", "new"]).unwrap(),
                },
            );
            let _ = rpc(&mut tls, &Tmsg::Open { fid: 2, mode: OREAD });
            let r_ctl = rpc(
                &mut tls,
                &Tmsg::Read {
                    fid: 2,
                    offset: 0,
                    count: 256,
                },
            );
            let (_, Rmsg::Read { data }) = Rmsg::decode(&r_ctl).unwrap() else {
                panic!("expected Rread on draw/new");
            };
            let ctl_str = std::str::from_utf8(data).unwrap();
            let cid = ctl_str.split_ascii_whitespace().next().unwrap();

            // Open /dev/draw/<cid>/data and draw a solid red rectangle at (10,10)-(50,40).
            let _ = rpc(
                &mut tls,
                &Tmsg::Walk {
                    fid: 1,
                    newfid: 3,
                    wnames: ninep::Elems::new(&["dev", "draw", cid, "data"]).unwrap(),
                },
            );
            let _ = rpc(&mut tls, &Tmsg::Open { fid: 3, mode: ORDWR });

            let mut batch = Vec::new();
            encode_msg(
                &DrawMsg::AllocImage {
                    id: 1,
                    screen_id: 0,
                    refresh: Refresh::None,
                    chan: Chan::RGBA32,
                    repl: true,
                    r: Rectangle::new(0, 0, 1, 1),
                    clipr: Rectangle::new(0, 0, 1, 1),
                    color: 0xFF22_33FF,
                },
                &mut batch,
            );
            encode_msg(
                &DrawMsg::Draw {
                    dst_id: 0,
                    src_id: 1,
                    mask_id: 0,
                    dstr: Rectangle::new(10, 10, 50, 40),
                    srcp: Point::ZERO,
                    maskp: Point::ZERO,
                },
                &mut batch,
            );
            encode_msg(&DrawMsg::Flush, &mut batch);

            let _ = rpc(
                &mut tls,
                &Tmsg::Write {
                    fid: 3,
                    offset: 0,
                    data: &batch,
                },
            );

            rcpu::write_frame(&mut TlsAuthIo(&mut tls), CHAN_EXIT, &[]).unwrap();
            let _ = tls.close_notify();
        });

        let cfg = Config {
            host: addr.to_string(),
            user: String::from("alice"),
            pass: String::from("testpass"),
            dom: String::from("planr.local"),
            export_dir: None,
            cmd: Some(String::from("draw-test")),
            gui: false,
            headless_png: Some(png_out.clone()),
            width: 128,
            height: 96,
        };
        let mut captured = Vec::new();
        let exit = run_session(&cfg, &mut captured).expect("rterm headless gui session");
        srv_thread.join().unwrap();
        assert_eq!(exit, b"");

        let png_bytes = fs::read(&png_out).expect("headless PNG written");
        let img = decode_png(&png_bytes).expect("valid PNG");
        assert_eq!(img.r, Rectangle::new(0, 0, 128, 96));
        let inside = img.get_pixel(25, 25);
        assert_eq!((inside.r, inside.g, inside.b), (0xFF, 0x22, 0x33));
        let outside = img.get_pixel(2, 2);
        assert_eq!((outside.r, outside.g, outside.b), (0xCC, 0xCC, 0xCC));
        let _ = fs::remove_file(&png_out);
    }
}

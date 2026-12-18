//! Running images under QEMU, interactively or as a headless boot test.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::arch::{Arch, Profile};

/// Must match the markers in `boot/9boot/src/main.rs` and `kernel/src/main.rs`.
const OK_MARKER: &str = "kernel: ok";
/// What the kernel prints when `halt` is written to `/dev/reboot`.
const HALT_MARKER: &str = "kernel: halt";
const KERNEL_PANIC: &str = "kernel: PANIC";
const LOADER_FAIL_MARKERS: &[&str] = &["9boot: PANIC", "9boot: error"];

/// What a boot test must see.
#[derive(Debug)]
pub(crate) enum Expect {
    /// The OK marker, a line containing each of these strings, no failure
    /// marker, and a clean power-off.
    Ok(&'static [&'static str]),
    /// A kernel panic whose report contains every one of these strings,
    /// then the failure power-off.
    Panic(&'static [&'static str]),
    /// As `Ok`, but the machine is halted through `/dev/reboot`
    /// ([`HALT_MARKER`]) in place of the OK marker: a real boot, whose init
    /// never exits.
    Halt(&'static [&'static str]),
}
const BANNER: &str = "Plan R 9boot";

/// Input for a boot test: once a console line contains `after`, `send` is
/// typed on the serial line.
#[derive(Debug)]
pub(crate) struct Typed {
    pub(crate) after: &'static str,
    pub(crate) send: &'static [u8],
}

/// CPUs QEMU gives the machine unless a test says otherwise.
pub(crate) const CPUS: u32 = 4;

/// The virtual machine beyond the profile.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Machine {
    pub(crate) cpus: u32,
    /// Let the guest reset itself; otherwise a reset exits QEMU.
    pub(crate) reboot: bool,
    /// Attach a secondary scratch `NVMe` disk (`sdN0`).
    pub(crate) nvme: bool,
    /// Attach a secondary scratch AHCI SATA disk (`sdE0`).
    pub(crate) ahci: bool,
    /// Attach a `qemu-xhci` host controller with a `usb-kbd` HID keyboard.
    pub(crate) xhci: bool,
    /// Attach a `virtio-net-pci` NIC on a restricted QEMU user netdev.
    pub(crate) net: bool,
    /// Attach a `virtio-gpu-pci` 2D display (1024x768).
    pub(crate) gpu: bool,
    /// Attach `virtio-keyboard-pci` and `virtio-tablet-pci` input devices.
    pub(crate) input: bool,
}

/// Network attachment mode for QEMU.
#[derive(Debug, Clone)]
pub(crate) enum NetMode {
    None,
    User,
    UserHostFwd { forwards: Vec<(u16, u16)> },
    PxeTftp { tftp_dir: PathBuf, bootfile: String },
    StreamServer { sock: PathBuf, mac: String },
    StreamClient { sock: PathBuf, mac: String },
}

#[allow(clippy::too_many_lines)]
fn command_with_net(
    arch: Arch,
    profile: &Profile,
    img: Option<&Path>,
    m: Machine,
    net: &NetMode,
    vars_tag: &str,
) -> Result<Command, String> {
    let fw = arch.firmware()?;
    let dir = crate::build_dir(arch);
    let vars = dir.join(format!("vars-{vars_tag}.fd"));
    std::fs::copy(&fw.vars, &vars).map_err(|e| format!("copying {}: {e}", fw.vars.display()))?;

    let mut c = Command::new(arch.qemu());
    c.args([
        "-machine",
        profile.machine,
        "-cpu",
        profile.cpu,
        "-smp",
        &m.cpus.to_string(),
        "-m",
        "2G",
    ]);
    c.args(arch.device_args()).args(arch.accel_args());
    c.arg("-drive")
        .arg(format!("if=pflash,format=raw,readonly=on,file={}", fw.code.display()));
    c.arg("-drive")
        .arg(format!("if=pflash,format=raw,file={}", vars.display()));
    if let Some(img) = img {
        c.arg("-drive").arg(format!(
            "if=none,id=disk,format=raw,file={}{}",
            img.display(),
            if vars_tag == "default" { "" } else { ",readonly=on" }
        ));
        c.args(["-device", "virtio-blk-pci,drive=disk"]);
    }
    c.args(["-device", "virtio-rng-pci"]);
    if m.nvme {
        let nvme_img = dir.join("nvme-scratch.img");
        let f = std::fs::File::create(&nvme_img).map_err(|e| format!("creating {}: {e}", nvme_img.display()))?;
        f.set_len(8 << 20)
            .map_err(|e| format!("sizing {}: {e}", nvme_img.display()))?;
        c.arg("-drive")
            .arg(format!("if=none,id=nvme0,format=raw,file={}", nvme_img.display()));
        c.args(["-device", "nvme,drive=nvme0,serial=planr-nvme"]);
    }
    if m.ahci {
        let sata_img = dir.join("ahci-scratch.img");
        let f = std::fs::File::create(&sata_img).map_err(|e| format!("creating {}: {e}", sata_img.display()))?;
        f.set_len(4 << 20)
            .map_err(|e| format!("sizing {}: {e}", sata_img.display()))?;
        c.arg("-drive")
            .arg(format!("if=none,id=sata0,format=raw,file={}", sata_img.display()));
        match arch {
            Arch::Amd64 => {
                // Q35 includes an ICH9 AHCI controller at 00:1f.2 with bus ide.0..5.
                c.args(["-device", "ide-hd,drive=sata0,bus=ide.0"]);
            }
            Arch::Arm64 => {
                c.args(["-device", "ich9-ahci,id=ahci0"]);
                c.args(["-device", "ide-hd,drive=sata0,bus=ahci0.0"]);
            }
        }
    }
    if m.xhci {
        c.args(["-device", "qemu-xhci,id=xhci0"]);
        c.args(["-device", "usb-kbd,bus=xhci0.0"]);
    }
    if m.gpu {
        c.args(["-device", "virtio-gpu-pci,id=gpu0,xres=1024,yres=768"]);
    }
    if m.input {
        c.args(["-device", "virtio-keyboard-pci"]);
        c.args(["-device", "virtio-tablet-pci"]);
    }
    match net {
        NetMode::None => {}
        NetMode::User => {
            c.args(["-netdev", "user,id=net0,restrict=on"]);
            c.args(["-device", "virtio-net-pci,netdev=net0,mac=52:54:00:12:34:56"]);
        }
        NetMode::UserHostFwd { forwards } => {
            // Note: QEMU SLIRP `restrict=on` drops `hostfwd` traffic; hostfwd
            // binds exclusively to `127.0.0.1` for local host<->guest interop.
            let mut arg = String::from("user,id=net0");
            for (host_p, guest_p) in forwards {
                use std::fmt::Write as _;
                let _ = write!(arg, ",hostfwd=tcp:127.0.0.1:{host_p}-:{guest_p}");
            }
            c.args(["-netdev", &arg]);
            c.args(["-device", "virtio-net-pci,netdev=net0,mac=52:54:00:12:34:56"]);
        }
        NetMode::PxeTftp { tftp_dir, bootfile } => {
            c.args([
                "-netdev",
                &format!(
                    "user,id=net0,restrict=on,tftp={},bootfile={bootfile}",
                    tftp_dir.display()
                ),
            ]);
            c.args([
                "-device",
                "virtio-net-pci,netdev=net0,mac=52:54:00:12:34:56,bootindex=1",
            ]);
        }
        NetMode::StreamServer { sock, mac } => {
            c.args([
                "-netdev",
                &format!("stream,id=net0,server=on,addr.type=unix,addr.path={}", sock.display()),
            ]);
            c.args(["-device", &format!("virtio-net-pci,netdev=net0,mac={mac}")]);
        }
        NetMode::StreamClient { sock, mac } => {
            c.args([
                "-netdev",
                &format!("stream,id=net0,server=off,addr.type=unix,addr.path={}", sock.display()),
            ]);
            c.args(["-device", &format!("virtio-net-pci,netdev=net0,mac={mac}")]);
        }
    }
    if !m.reboot {
        c.arg("-no-reboot");
    }
    Ok(c)
}

fn command(arch: Arch, profile: &Profile, img: &Path, m: Machine) -> Result<Command, String> {
    let net = if m.net { NetMode::User } else { NetMode::None };
    command_with_net(arch, profile, Some(img), m, &net, "default")
}

pub(crate) fn run_interactive(arch: Arch, img: &Path, gui: bool) -> Result<(), String> {
    let m = Machine {
        cpus: CPUS,
        reboot: true,
        nvme: false,
        ahci: false,
        xhci: false,
        net: true,
        gpu: gui,
        input: gui,
    };
    let mut c = command(arch, &arch.profiles()[0], img, m)?;
    // mon:stdio multiplexes the monitor onto the console: Ctrl-A X quits.
    c.args(["-serial", "mon:stdio"]);
    if !gui {
        c.args(["-display", "none"]);
    }
    crate::sh(c)
}

/// Strips ANSI/VT100 escape sequences and carriage returns from firmware
/// console output.
fn strip_escapes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\x1b' => match it.next() {
                Some('[') => {
                    // CSI: parameters, then one final byte in @..~.
                    for c in it.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // Character-set designation: ESC ( B, ESC ) 0, …
                Some('(' | ')' | '*' | '+') => {
                    it.next();
                }
                _ => {} // other two-character escapes
            },
            '\r' => {}
            c => out.push(c),
        }
    }
    out
}

/// Where [`run_test`] keeps the serial log of `test` on `profile`.
pub(crate) fn log_path(arch: Arch, test: &str, profile: &Profile) -> PathBuf {
    crate::build_dir(arch).join(format!("serial-{test}-{}.log", profile.name))
}

/// Lines not echoed to the terminal: table dump bytes, and `toracle`'s
/// report (`xtask oracle` says how each script went).
const QUIET: &[&str] = &["acpidump: = ", "oracle: "];

/// The ways in to a test that hangs: `PLANR_MONITOR=path` puts QEMU's
/// monitor on a Unix socket (`info registers -a` shows every CPU without
/// stopping the guest), and `PLANR_GDB=port` starts a gdb stub.
fn debug_hooks(c: &mut Command) {
    match std::env::var("PLANR_MONITOR") {
        Ok(path) => c.args(["-monitor", &format!("unix:{path},server,nowait")]),
        Err(_) => c.args(["-monitor", "none"]),
    };
    if let Ok(port) = std::env::var("PLANR_GDB") {
        c.args(["-gdb", &format!("tcp:127.0.0.1:{port}")]);
    }
}

/// Boots `img` headless, types `input` as the console asks for it, and
/// checks the console and QEMU's exit status against `expect`, within
/// `timeout_secs`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_test(
    arch: Arch,
    profile: &Profile,
    test: &str,
    img: &Path,
    m: Machine,
    expect: &Expect,
    input: &[Typed],
    timeout_secs: u64,
) -> Result<(), String> {
    let c = command(arch, profile, img, m)?;
    run_command_test(arch, profile, test, c, expect, input, timeout_secs)
}

/// Diskless UEFI PXE/TFTP boot test via QEMU user-mode TFTP (`-netdev user,tftp=...,bootfile=...`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_pxe_test(
    arch: Arch,
    profile: &Profile,
    test: &str,
    tftp_dir: &Path,
    bootfile: &str,
    expect: &Expect,
    input: &[Typed],
    timeout_secs: u64,
) -> Result<(), String> {
    let m = Machine {
        cpus: 2,
        reboot: false,
        nvme: false,
        ahci: false,
        xhci: false,
        net: true,
        gpu: false,
        input: false,
    };
    let net = NetMode::PxeTftp {
        tftp_dir: tftp_dir.to_path_buf(),
        bootfile: bootfile.to_string(),
    };
    let c = command_with_net(arch, profile, None, m, &net, "pxe")?;
    run_command_test(arch, profile, test, c, expect, input, timeout_secs)
}

fn run_command_test(
    arch: Arch,
    profile: &Profile,
    test: &str,
    mut c: Command,
    expect: &Expect,
    input: &[Typed],
    timeout_secs: u64,
) -> Result<(), String> {
    c.args(["-display", "none", "-serial", "stdio"]);
    debug_hooks(&mut c);
    let stdin = if input.is_empty() {
        Stdio::null()
    } else {
        Stdio::piped()
    };
    c.stdin(stdin).stdout(Stdio::piped()).stderr(Stdio::inherit());
    let mut child = c.spawn().map_err(|e| format!("{}: {e}", arch.qemu()))?;
    let mut keyboard = child.stdin.take();
    let mut typed = 0;

    let stdout = child.stdout.take().expect("piped");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).split(b'\n') {
            let Ok(line) = line else { break };
            if tx.send(String::from_utf8_lossy(&line).into_owned()).is_err() {
                break;
            }
        }
    });

    let log_path = log_path(arch, test, profile);
    let mut log = std::fs::File::create(&log_path).map_err(|e| format!("{}: {e}", log_path.display()))?;
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let (mut ok, mut failed, mut panicked, mut echo) = (false, None, false, false);
    let needles: &[&str] = match expect {
        Expect::Ok(n) | Expect::Panic(n) | Expect::Halt(n) => n,
    };
    let mut seen = vec![false; needles.len()];
    let outcome = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(raw) => {
                let line = strip_escapes(&raw);
                let _ = writeln!(log, "{line}");
                echo |= line.contains(BANNER);
                if echo && !line.trim().is_empty() && !QUIET.iter().any(|q| line.contains(q)) {
                    println!("[{arch}] {line}");
                }
                ok |= line.contains(if matches!(expect, Expect::Halt(_)) {
                    HALT_MARKER
                } else {
                    OK_MARKER
                });
                panicked |= line.contains(KERNEL_PANIC);
                for (s, n) in seen.iter_mut().zip(needles) {
                    *s |= line.contains(n);
                }
                if let (Some(t), Some(k)) = (input.get(typed), keyboard.as_mut())
                    && line.contains(t.after)
                {
                    typed += 1;
                    if k.write_all(t.send).and_then(|()| k.flush()).is_err() {
                        break Some(format!("cannot type {:?}", t.after));
                    }
                }
                let fail_marker = LOADER_FAIL_MARKERS.iter().any(|m| line.contains(m))
                    || (!matches!(expect, Expect::Panic(_)) && line.contains(KERNEL_PANIC));
                if failed.is_none() && fail_marker {
                    failed = Some(line.trim().to_string());
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break None,
            Err(mpsc::RecvTimeoutError::Timeout) => break Some(format!("timed out after {timeout_secs}s")),
        }
    };
    if outcome.is_some() {
        let _ = child.kill();
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    let fail = |why: String| Err(format!("{why} (serial log: {})", log_path.display()));
    if let Some(why) = outcome.or(failed) {
        return fail(why);
    }
    if let Some(t) = input.get(typed) {
        return fail(format!("console never asked for input after {:?}", t.after));
    }
    check_outcome(arch, expect, ok, panicked, needles, &seen, status).or_else(fail)
}

fn check_outcome(
    arch: Arch,
    expect: &Expect,
    ok: bool,
    panicked: bool,
    needles: &[&str],
    seen: &[bool],
    status: std::process::ExitStatus,
) -> Result<(), String> {
    let want_status = match expect {
        Expect::Ok(_) if !ok => return Err(format!("QEMU exited ({status}) without {OK_MARKER:?}")),
        Expect::Halt(_) if !ok => return Err(format!("QEMU exited ({status}) without {HALT_MARKER:?}")),
        Expect::Ok(_) | Expect::Halt(_) => {
            if let Some((n, _)) = needles.iter().zip(seen).find(|(_, s)| !**s) {
                return Err(format!("console lacks {n:?}"));
            }
            arch.success_status()
        }
        Expect::Panic(_) if !panicked => return Err(format!("QEMU exited ({status}) without {KERNEL_PANIC:?}")),
        Expect::Panic(_) => {
            if let Some((n, _)) = needles.iter().zip(seen).find(|(_, s)| !**s) {
                return Err(format!("panic report lacks {n:?}"));
            }
            arch.failure_status()
        }
    };
    let status_ok = match expect {
        Expect::Halt(_) => status.code() == Some(0) || status.code() == Some(want_status),
        _ => status.code() == Some(want_status),
    };
    if status_ok {
        Ok(())
    } else {
        Err(format!("QEMU exited with {status}, expected {want_status}"))
    }
}

/// Live interactive QEMU session for multi-VM and host-interop tests.
pub(crate) struct VmSession {
    arch: Arch,
    label: String,
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    rx: mpsc::Receiver<String>,
    log: std::fs::File,
    log_path: PathBuf,
    echo: bool,
}

impl VmSession {
    pub(crate) fn spawn(
        arch: Arch,
        profile: &Profile,
        label: &str,
        img: &Path,
        m: Machine,
        net: &NetMode,
    ) -> Result<Self, String> {
        Self::spawn_with_qmp(arch, profile, label, img, m, net, None)
    }

    pub(crate) fn spawn_with_qmp(
        arch: Arch,
        profile: &Profile,
        label: &str,
        img: &Path,
        m: Machine,
        net: &NetMode,
        qmp_sock: Option<&Path>,
    ) -> Result<Self, String> {
        let mut c = command_with_net(arch, profile, Some(img), m, net, label)?;
        c.args(["-display", "none", "-serial", "stdio", "-monitor", "none"]);
        if let Some(sock) = qmp_sock {
            let _ = std::fs::remove_file(sock);
            c.args(["-qmp", &format!("unix:{},server=on,wait=off", sock.display())]);
        }
        c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        let mut child = c.spawn().map_err(|e| format!("{}: {e}", arch.qemu()))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("piped");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).split(b'\n') {
                let Ok(line) = line else { break };
                if tx.send(String::from_utf8_lossy(&line).into_owned()).is_err() {
                    break;
                }
            }
        });
        let lp = log_path(arch, label, profile);
        let log = std::fs::File::create(&lp).map_err(|e| format!("{}: {e}", lp.display()))?;
        Ok(Self {
            arch,
            label: label.to_string(),
            child,
            stdin,
            rx,
            log,
            log_path: lp,
            echo: false,
        })
    }

    pub(crate) fn wait_for(&mut self, needle: &str, timeout_secs: u64) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!(
                    "{}: timed out waiting for {needle:?} (log: {})",
                    self.label,
                    self.log_path.display()
                ));
            }
            match self.rx.recv_timeout(left) {
                Ok(raw) => {
                    let line = strip_escapes(&raw);
                    let _ = writeln!(self.log, "{line}");
                    self.echo |= line.contains(BANNER);
                    if self.echo && !line.trim().is_empty() {
                        println!("[{}:{}] {line}", self.arch, self.label);
                    }
                    if line.contains(KERNEL_PANIC) || LOADER_FAIL_MARKERS.iter().any(|m| line.contains(m)) {
                        return Err(format!(
                            "{}: kernel/loader failed: {} (log: {})",
                            self.label,
                            line.trim(),
                            self.log_path.display()
                        ));
                    }
                    if line.contains(needle) {
                        return Ok(());
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(format!(
                        "{}: QEMU exited before {needle:?} (log: {})",
                        self.label,
                        self.log_path.display()
                    ));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(format!(
                        "{}: timed out waiting for {needle:?} (log: {})",
                        self.label,
                        self.log_path.display()
                    ));
                }
            }
        }
    }

    pub(crate) fn send(&mut self, data: &[u8]) -> Result<(), String> {
        let Some(k) = self.stdin.as_mut() else {
            return Err(format!("{}: stdin closed", self.label));
        };
        k.write_all(data)
            .and_then(|()| k.flush())
            .map_err(|e| format!("{}: send failed: {e}", self.label))
    }

    pub(crate) fn halt_and_wait(mut self, timeout_secs: u64) {
        let _ = self.send(b"echo halt >/dev/reboot\r");
        let _ = self.wait_for(HALT_MARKER, timeout_secs);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for VmSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::strip_escapes;

    #[test]
    fn strips_csi_and_cr() {
        assert_eq!(strip_escapes("\x1b[0m\x1b[2J\x1b[01;01HPlan R\r"), "Plan R");
        assert_eq!(strip_escapes("a\x1b(Bb"), "ab");
        assert_eq!(strip_escapes("plain"), "plain");
    }
}

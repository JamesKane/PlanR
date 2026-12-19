//! `cargo xtask`: the Plan R host build tool.
//!
//! Host zone (ADR 0006): may use `std` and host programs (cargo, QEMU, the
//! firmware images), but no crates.io dependencies, and nothing here ships.

mod acpidump;
mod arch;
mod crc32;
mod demangle;
mod deploy;
mod deps;
mod image;
mod json;
mod ksyms;
mod netboot;
mod oracle;
mod qemu;
mod qmp;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use arch::Arch;
use qemu::Expect;

const USAGE: &str = "\
usage: cargo xtask <command> [options]

commands:
  build    build 9boot, the kernel and the boot archive for the target arch(es)
  image    build, then write the bootable GPT disk image
  qemu     build, write the image, and boot it interactively in QEMU
  test     host unit tests, then headless QEMU boot tests
  netboot  build and serve kernels/archives over TFTP (default 0.0.0.0:69)
  deploy   safely deploy to a physical reference board (x870e|opi6p)
  deps     check the dependency rule (ADR 0001)
  acpidump boot QEMU and write its ACPI tables to oracle/acpi-corpus
  oracle   run oracle/{rc,cmd}'s scripts on plan9port and in QEMU, and compare
  ci       everything CI runs: fmt, clippy, deps, test, oracle

options:
  --arch amd64|arm64|all   target architecture (default: all; qemu: amd64)
  --release                optimized build
  --gui                    qemu: show a display window
  --timeout SECS           test: per-boot timeout (default 120)
  --all-profiles           test: boot every QEMU profile (ci does this)
  --only NAME              test: run only the boot test NAME (e.g. cons)
  --config FILE            image, qemu: use FILE as plan9.ini (e.g.
                           scripts/hwcheck.ini for the boards)
  --gefs                   image, qemu, deploy: build/flash persistent gefs root
  --split-parts            image: write standalone planr-esp.img + planr-gefs.img
  --bind ADDR:PORT         netboot: UDP bind address (default 0.0.0.0:69)
  --machine x870e|opi6p    deploy: target reference board
  --host HOST              deploy: override board SSH host
  --one-shot               deploy: write planr/nextboot.ini instead of plan9.ini
  --dry-run                deploy: preflight checks only (write nothing)
  --reboot                 deploy: reboot target after installing
";

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone)]
struct Opts {
    arches: Vec<Arch>,
    release: bool,
    gui: bool,
    timeout: u64,
    /// Boot every QEMU profile, not just each arch's first.
    all_profiles: bool,
    /// test: run only the boot test of this name.
    only: Option<String>,
    /// image, qemu: the `plan9.ini` to put on the image instead of [`CONFIG`].
    config: Option<PathBuf>,
    /// image, qemu, deploy: build/flash a persistent `gefs` root image.
    gefs: bool,
    /// image: write standalone `planr-esp.img` and `planr-gefs.img`.
    split_parts: bool,
    /// netboot: UDP listen address (`0.0.0.0:69`).
    bind: String,
    /// deploy: target reference machine (`x870e` or `opi6p`).
    machine: Option<String>,
    /// deploy: override board SSH host.
    host: Option<String>,
    /// deploy: install one-shot `nextboot.ini` instead of `plan9.ini`.
    one_shot: bool,
    /// deploy: run preflight checks without writing.
    dry_run: bool,
    /// deploy: reboot the target board after staging.
    reboot: bool,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<(), String> {
    let Some((cmd, rest)) = args.split_first() else {
        print!("{USAGE}");
        return Ok(());
    };
    let opts = parse_opts(rest, cmd == "qemu")?;
    match cmd.as_str() {
        "build" => build(&opts).map(drop),
        "image" => images(&opts).map(drop),
        "qemu" => {
            let [arch] = opts.arches[..] else {
                return Err("qemu boots one arch at a time; pass --arch amd64 or --arch arm64".into());
            };
            let single = Opts {
                arches: vec![arch],
                ..opts.clone()
            };
            let img = images(&single)?.remove(0);
            qemu::run_interactive(arch, &img, opts.gui)
        }
        "test" => test(&opts),
        "netboot" => serve_netboot(&opts),
        "deploy" => run_deploy(&opts),
        "deps" => deps::check(&root()),
        "acpidump" => acpidump::run(&opts),
        "oracle" => oracle::run(&opts),
        "ci" => ci(&opts),
        "help" | "-h" | "--help" => {
            print!("{USAGE}");
            Ok(())
        }
        _ => Err(format!("unknown command {cmd:?}\n{USAGE}")),
    }
}

fn parse_opts(args: &[String], single_default: bool) -> Result<Opts, String> {
    let mut opts = Opts {
        arches: if single_default {
            vec![Arch::Amd64]
        } else {
            Arch::ALL.to_vec()
        },
        release: false,
        gui: false,
        timeout: 120,
        all_profiles: false,
        only: None,
        config: None,
        gefs: false,
        split_parts: false,
        bind: String::from("0.0.0.0:69"),
        machine: None,
        host: None,
        one_shot: false,
        dry_run: false,
        reboot: false,
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--arch" => {
                let v = it.next().ok_or("--arch needs a value")?;
                opts.arches = if v == "all" {
                    Arch::ALL.to_vec()
                } else {
                    vec![v.parse()?]
                };
            }
            "--release" => opts.release = true,
            "--gui" => opts.gui = true,
            "--all-profiles" => opts.all_profiles = true,
            "--gefs" => opts.gefs = true,
            "--split-parts" => opts.split_parts = true,
            "--bind" => opts.bind.clone_from(it.next().ok_or("--bind needs ADDR:PORT")?),
            "--machine" => opts.machine = Some(it.next().ok_or("--machine needs x870e or opi6p")?.clone()),
            "--host" => opts.host = Some(it.next().ok_or("--host needs a hostname or IP")?.clone()),
            "--one-shot" => opts.one_shot = true,
            "--dry-run" => opts.dry_run = true,
            "--reboot" => opts.reboot = true,
            "--only" => opts.only = Some(it.next().ok_or("--only needs a test name")?.clone()),
            "--config" => opts.config = Some(it.next().ok_or("--config needs a file")?.into()),
            "--timeout" => {
                let v = it.next().ok_or("--timeout needs a value")?;
                opts.timeout = v.parse().map_err(|_| format!("bad --timeout {v:?}"))?;
            }
            _ => return Err(format!("unknown option {a:?}")),
        }
    }
    Ok(opts)
}

/// The workspace root.
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives in the workspace")
        .to_path_buf()
}

/// Output directory for one architecture's artifacts.
fn build_dir(arch: Arch) -> PathBuf {
    root().join("build").join(arch.name())
}

fn cargo() -> Command {
    let mut c = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    c.current_dir(root());
    c
}

/// Runs a command, failing with its description if it does not succeed.
pub(crate) fn sh(mut cmd: Command) -> Result<(), String> {
    let desc = format!("{cmd:?}");
    let status = cmd.status().map_err(|e| format!("{desc}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{desc}: {status}"))
    }
}

/// Built artifacts for one architecture.
#[derive(Debug, Clone)]
struct Built {
    arch: Arch,
    loader: PathBuf,
    kernel: PathBuf,
    archive: PathBuf,
    files: Vec<(String, Vec<u8>, u32)>,
}

/// User programs for the boot archive: each package, and the binaries of
/// it. Each goes in `/$cputype/bin` ([`archive_path`]).
const USER_PROGRAMS: &[(&str, &[&str])] = &[
    ("acme", &["acme"]),
    ("awk", &["awk"]),
    ("boot", &["boot"]),
    ("diff", &["diff"]),
    ("dossrv", &["dossrv"]),
    ("gefs_cmd", &["gefs"]),
    ("grep", &["grep"]),
    ("init", &["init"]),
    ("mk", &["mk"]),
    ("plumber", &["plumber"]),
    ("ramfs", &["ramfs"]),
    ("rc", &["rc"]),
    ("rio", &["rio"]),
    ("sam", &["sam", "samterm"]),
    ("tar", &["tar"]),
    (
        "cmds",
        &[
            "aan",
            "authsrv",
            "basename",
            "bind",
            "cat",
            "chmod",
            "cleanname",
            "cmp",
            "cp",
            "cpu",
            "date",
            "diskgpt",
            "diskparts",
            "du",
            "echo",
            "exportfs",
            "factotum",
            "gunzip",
            "gzip",
            "hget",
            "import",
            "ipconfig",
            "keyfs",
            "listen",
            "ls",
            "mkdir",
            "mount",
            "mv",
            "ndbcs",
            "ndbdns",
            "ndbquery",
            "newns",
            "ns",
            "ping",
            "plumb",
            "ps",
            "pwd",
            "rm",
            "secstore",
            "secstored",
            "sed",
            "seq",
            "sleep",
            "sort",
            "srv",
            "srvfs",
            "stats",
            "strings",
            "tail",
            "tee",
            "test",
            "tlsclient",
            "tlssrv",
            "touch",
            "tr",
            "uniq",
            "unmount",
            "usbd",
            "usbkb",
            "wc",
            "winwatch",
            "xd",
        ],
    ),
    (
        "utest",
        &[
            "tmem", "targs", "texec", "tfault", "tfile", "tproc", "tnote", "t9p", "tcons", "tlibr", "tsys", "tramfs",
            "trc", "toracle", "tdraw",
        ],
    ),
];

/// Where a program goes in the archive, as in Plan 9's tree: `boot` in
/// `/boot`, which the kernel runs; init in `/$cputype`; the rest in
/// `/$cputype/bin`, `newns` as `auth/newns`.
fn archive_path(arch: Arch, bin: &str) -> String {
    match bin {
        "boot" => String::from("boot/boot"),
        "init" => format!("{arch}/init"),
        "newns" => format!("{arch}/bin/auth/newns"),
        "keyfs" => format!("{arch}/bin/auth/keyfs"),
        "authsrv" => format!("{arch}/bin/auth/authsrv"),
        "factotum" => format!("{arch}/bin/auth/factotum"),
        "secstored" => format!("{arch}/bin/auth/secstored"),
        "secstore" => format!("{arch}/bin/auth/secstore"),
        "diskparts" => format!("{arch}/bin/disk/parts"),
        "diskgpt" => format!("{arch}/bin/disk/gpt"),
        "usbd" => format!("{arch}/bin/usb/usbd"),
        "usbkb" => format!("{arch}/bin/usb/kb"),
        "ndbcs" => format!("{arch}/bin/ndb/cs"),
        "ndbdns" => format!("{arch}/bin/ndb/dns"),
        "ndbquery" => format!("{arch}/bin/ndb/query"),
        "ipconfig" => format!("{arch}/bin/ip/ipconfig"),
        "ping" => format!("{arch}/bin/ip/ping"),
        _ => format!("{arch}/bin/{bin}"),
    }
}

/// The files of the installed tree that are not programs: `root/` as it
/// is (`/lib/namespace`, `/rc/bin`, `/rc/lib/rcmain`, `/sys/test`, …).
/// A file starting `#!` is executable.
fn root_files() -> Result<Vec<(String, Vec<u8>, u32)>, String> {
    fn walk(dir: &Path, prefix: &str, out: &mut Vec<(String, Vec<u8>, u32)>) -> Result<(), String> {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?
            .collect::<Result<_, _>>()
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        entries.sort_by_key(fs::DirEntry::file_name);
        for e in entries {
            let name = e
                .file_name()
                .into_string()
                .map_err(|n| format!("{}: not UTF-8", n.display()))?;
            let path = e.path();
            let at = format!("{prefix}{name}");
            if path.is_dir() {
                walk(&path, &format!("{at}/"), out)?;
            } else {
                let data = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                let mode = if data.starts_with(b"#!") { 0o755 } else { 0o644 };
                out.push((at, data, mode));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(&root().join("root"), "", &mut out)?;
    Ok(out)
}

/// An archived file entry: `(relative path, bytes, unix mode)`.
type ArchiveFile = (String, Vec<u8>, u32);

/// Builds the user programs for `arch` and packs them into the boot
/// archive ([`archive_path`]), with `root/` ([`root_files`]) and the
/// oracle scripts.
fn build_archive(arch: Arch, release: bool) -> Result<(PathBuf, Vec<ArchiveFile>), String> {
    let profile = if release { "release" } else { "debug" };
    let mut files = Vec::new();
    for &(package, bins) in USER_PROGRAMS {
        let mut c = cargo();
        c.args(["build", "-p", package, "--target", arch.kernel_target()]);
        if release {
            c.arg("--release");
        }
        sh(c)?;
        for bin in bins {
            let path = root().join("target").join(arch.kernel_target()).join(profile).join(bin);
            let data = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            files.push((archive_path(arch, bin), data, 0o755));
        }
    }
    files.extend(root_files()?);
    for (name, data) in oracle::archive_files()? {
        files.push((name, data, 0o644));
    }
    let entries: Vec<bootarc::File<'_>> = files
        .iter()
        .map(|(name, data, mode)| bootarc::File {
            name,
            mode: *mode,
            data,
        })
        .collect();
    let archive = bootarc::build(&entries).map_err(|e| e.to_string())?;
    let out = build_dir(arch).join("boot.arc");
    fs::create_dir_all(build_dir(arch)).map_err(|e| e.to_string())?;
    fs::write(&out, archive).map_err(|e| format!("{}: {e}", out.display()))?;
    Ok((out, files))
}

fn build(opts: &Opts) -> Result<Vec<Built>, String> {
    let profile = if opts.release { "release" } else { "debug" };
    let one = |package: &str, target: &str, file: &str| -> Result<PathBuf, String> {
        let mut c = cargo();
        c.args(["build", "-p", package, "--target", target]);
        if opts.release {
            c.arg("--release");
        }
        sh(c)?;
        Ok(root().join("target").join(target).join(profile).join(file))
    };
    opts.arches
        .iter()
        .map(|&arch| {
            let loader = one("nineboot", arch.uefi_target(), "9boot.efi")?;
            let linked = one("kernel", arch.kernel_target(), "kernel")?;
            let kernel = build_dir(arch).join("kernel");
            fs::create_dir_all(build_dir(arch)).map_err(|e| e.to_string())?;
            ksyms::embed(arch, &linked, &kernel)?;
            let (archive, files) = build_archive(arch, opts.release)?;
            Ok(Built {
                arch,
                loader,
                kernel,
                archive,
                files,
            })
        })
        .collect()
}

/// Default boot configuration for interactive images.
const CONFIG: &str = "# Plan R boot configuration (see kernel/src/port/config.rs)\n";

/// A headless QEMU boot test: an image with its own `plan9.ini`, and what
/// the console must show.
#[derive(Debug)]
struct BootTest {
    name: &'static str,
    config: &'static str,
    expect: Expect,
    /// Boot every profile under `--all-profiles`, not just the first.
    every_profile: bool,
    /// Only for this architecture (the test exercises arch-specific code).
    only: Option<Arch>,
    machine: qemu::Machine,
    /// What to type, and after which console line.
    input: &'static [qemu::Typed],
}

const FOUR_CPUS: qemu::Machine = qemu::Machine {
    cpus: qemu::CPUS,
    reboot: false,
    nvme: false,
    ahci: false,
    xhci: false,
    net: false,
    gpu: false,
    input: false,
};

const FOUR_CPUS_STORAGE: qemu::Machine = qemu::Machine {
    cpus: qemu::CPUS,
    reboot: false,
    nvme: true,
    ahci: true,
    xhci: true,
    net: true,
    gpu: true,
    input: true,
};

/// What the kernel prints when init, having run every test program,
/// exits normally.
const INIT_OK: &str = "kernel: init exited normally";

/// What a real boot's interactive `rc` (init, termrc and the profile,
/// which execs `rc -i`) waits to be typed, step by step: `tcons`, run from
/// it, then a session of its own; then, once init has started rc again,
/// the halt. Each `rc` step waits for what the one before printed, which
/// is worked out (as `$#x^words`) so that the echo of what was typed
/// cannot match it.
const CONS_INPUT: &[qemu::Typed] = &[
    // Typed ahead: the console keeps it for the first reader, rc.
    qemu::Typed {
        after: "cons: input on",
        send: b"tcons\r",
    },
    qemu::Typed {
        after: "tcons: type a line",
        send: b"hello, console\r",
    },
    qemu::Typed {
        after: "tcons: edit",
        send: b"abx\x08c\rjunk\x15ok\r\xc3\xa9\x08z\rpart\x04\x04",
    },
    qemu::Typed {
        after: "tcons: raw",
        send: b"r\x7fq\r",
    },
    qemu::Typed {
        after: "tcons: interrupt",
        send: b"\x7f",
    },
    // tcons reads the first line and exits; rc reads the second: tcons's
    // status, a prompt of its own, a variable, and a command.
    qemu::Typed {
        after: "tcons: after",
        send: b"still here\r~ $status '' && echo tcons^' 'passed; p=rc; prompt=($p^'% ' $p^'+ '); x=(a b c); echo $#x^words\r",
    },
    // A syntax error and an error in a command, neither ending it.
    qemu::Typed {
        after: "3words",
        send: b"echo (\r",
    },
    qemu::Typed {
        after: "/fd/0:4: syntax error",
        send: b"echo (a b)^(c d e)\r",
    },
    // A command over two lines, the second prompted for as such.
    qemu::Typed {
        after: "mismatched list lengths",
        send: b"for(i in 1 2)\r echo $i^-loop\r",
    },
    // A here document, its lines prompted for too.
    qemu::Typed {
        after: "2-loop",
        send: b"cat <<EOF\rhere $x\rEOF\r",
    },
    // DEL stops a loop and gets back to the prompt.
    qemu::Typed {
        after: "here a b c",
        send: b"echo $#x^loops; while(){}\r",
    },
    qemu::Typed {
        after: "3loops",
        send: b"\x7fecho $#x^after\r",
    },
    // Or runs `sigint`.
    qemu::Typed {
        after: "3after",
        send: b"fn sigint {stop=1; echo $#x^caught}; echo $#x^armed; while(~ $#stop 0){}; echo $#x^done\r",
    },
    qemu::Typed {
        after: "3armed",
        send: b"\x7f",
    },
    // Exercise diff, awk, mk, and cpurc interactively in /tmp.
    qemu::Typed {
        after: "3done",
        send: b"mkdir /tmp/p3; cd /tmp/p3; echo one >a; echo two >b; diff a b | awk '/^>/{print \"p3-\" $2}'; awk 'BEGIN{printf \"out: a b\\n\\tcat $prereq | wc -l >$target\\n\"}' >mkfile && mk out && test -x /rc/bin/cpurc && echo p3mk-^`{cat out}\r",
    },
    // ^D ends it, running `sigexit`; init starts rc again, which halts
    // the machine.
    qemu::Typed {
        after: "p3mk-2",
        send: b"fn sigexit {echo $#x^bye}\r\x04",
    },
    qemu::Typed {
        after: "init: starting /bin/rc",
        send: b"echo halt >/dev/reboot\r",
    },
];

const BOOT_TESTS: &[BootTest] = &[
    // The kernel runs its in-kernel tests, then init runs the test
    // programs, and the kernel powers off.
    BootTest {
        name: "boot",
        config: "# Plan R test image\ntest=1\n",
        expect: Expect::Ok(&[
            INIT_OK,
            "sd: nvme read, write, flush, and reset: ok",
            "sd: ahci read, write, flush, and reset: ok",
            "usb: xhci enumerates HID keyboard: ok",
            "rng: virtio-rng seeds CSPRNG and survives reset: ok",
            "net: virtio-net exchanges ARP and survives reset: ok",
            "ip: loopback TCPv4/TCPv6 and UDPv4/UDPv6 end-to-end: ok",
            "display: active backend renders scanout: ok",
            "gpu: virtio-gpu scanout and reset rebind: ok",
            "input: virtio-input enumerated and survives reset: ok",
        ]),
        every_profile: true,
        only: None,
        machine: FOUR_CPUS_STORAGE,
        input: &[],
    },
    // Console input, and a real boot: boot, init, termrc and the
    // profile's interactive rc, which the harness types to: tcons, then a
    // session, then (in the rc init starts next) the halt. The typed line
    // must be echoed.
    BootTest {
        name: "cons",
        config: "# Plan R console input test image\ntest=cons\n",
        expect: Expect::Halt(&[
            "cons: input on",
            "hello, console",
            "tcons passed",
            // What rc prints beyond what its steps wait for.
            "rc+ ",
            "1-loop",
            "3caught",
            "p3-two",
            "3bye",
        ]),
        every_profile: false,
        only: None,
        machine: FOUR_CPUS,
        input: CONS_INPUT,
    },
    // One CPU: the SMP code must cope with having nothing to start.
    BootTest {
        name: "uniprocessor",
        config: "# Plan R test image\ntest=1\n",
        expect: Expect::Ok(&[INIT_OK]),
        every_profile: false,
        only: None,
        machine: qemu::Machine {
            cpus: 1,
            reboot: false,
            nvme: false,
            ahci: false,
            xhci: false,
            net: false,
            gpu: false,
            input: false,
        },
        input: &[],
    },
    // The amd64 fallbacks KVM would otherwise hide: xAPIC registers in
    // MMIO, and the one-shot count timer instead of TSC-deadline mode.
    BootTest {
        name: "legacy-apic",
        config: "# Plan R test image: xAPIC, one-shot timer\ntest=1\napic=xapic\napictimer=oneshot\n",
        expect: Expect::Ok(&[]),
        every_profile: false,
        only: Some(Arch::Amd64),
        machine: FOUR_CPUS,
        input: &[],
    },
    // TSC calibration against the PIT, the fallback for machines with no
    // HPET (the in-kernel tests cross-check it against the HPET).
    BootTest {
        name: "pit-calibration",
        config: "# Plan R test image: TSC calibrated by the PIT\ntest=1\ntsc=pit\n",
        expect: Expect::Ok(&["clock: TSC", "(Pit)"]),
        every_profile: false,
        only: Some(Arch::Amd64),
        machine: FOUR_CPUS,
        input: &[],
    },
    // Every PCI driver on its legacy INTx pin instead of MSI: the pin is routed through ACPI
    // `_PRT`, the handler masks the function and the driver re-arms it. The NVMe and AHCI
    // tests fail unless a completion interrupt is actually taken.
    BootTest {
        name: "intx",
        config: "# Plan R test image: legacy INTx, no MSI\ntest=1\nnomsi=1\n",
        expect: Expect::Ok(&["xHCI", "INTx"]),
        every_profile: false,
        only: None,
        machine: FOUR_CPUS_STORAGE,
        input: &[],
    },
    // A deliberate fatal page fault must produce a full trap report.
    BootTest {
        name: "trap",
        config: "# Plan R trap test image\ntest=trap\n",
        expect: Expect::Panic(&[
            "kernel: PANIC: trap:",
            "address 0xffff9000dead0000",
            "backtrace:",
            // Symbolized: #0 is the faulting read in trap_test.
            "kernel::trap_test+0x",
            "#1 0x",
        ]),
        every_profile: false,
        only: None,
        machine: FOUR_CPUS,
        input: &[],
    },
    // Overflowing a kernel stack must produce a report, not a hang or a
    // reset: on an application processor, then on the boot CPU, whose
    // overflow stacks are found differently on arm64.
    BootTest {
        name: "overflow",
        config: "# Plan R stack overflow test image\ntest=overflow\n",
        expect: Expect::Panic(&[
            "ktest: overflowing CPU",
            "kernel stack overflow",
            "backtrace:",
            "overflow_stack::recurse+0x",
        ]),
        every_profile: false,
        only: None,
        machine: FOUR_CPUS,
        input: &[],
    },
    BootTest {
        name: "overflow-boot-cpu",
        config: "# Plan R stack overflow test image\ntest=overflow\n",
        expect: Expect::Panic(&[
            "ktest: overflowing the boot CPU",
            "kernel stack overflow",
            "overflow_stack::recurse+0x",
        ]),
        every_profile: false,
        only: None,
        machine: qemu::Machine {
            cpus: 1,
            reboot: false,
            nvme: false,
            ahci: false,
            xhci: false,
            net: false,
            gpu: false,
            input: false,
        },
        input: &[],
    },
    // The table dump `cargo xtask acpidump` captures the corpus with.
    BootTest {
        name: "acpidump",
        config: "# Plan R ACPI dump test image\ntest=acpidump\n",
        expect: Expect::Ok(&["acpidump: table XSDT", "acpidump: table DSDT", "acpidump: end"]),
        every_profile: false,
        only: None,
        machine: FOUR_CPUS,
        input: &[],
    },
    // The kernel resets warm; 9boot must find the log ring the first boot
    // wrote, save it to the boot volume, and show how it ended.
    BootTest {
        name: "log-ring",
        config: "# Plan R log ring test image\ntest=reset\n",
        expect: Expect::Ok(&[
            "9boot: BootNext = ",
            "9boot: saved boot 1's log",
            "9boot: it ends: ktest: warm reset to check the log ring",
            "log: ring at",
        ]),
        every_profile: false,
        only: None,
        machine: qemu::Machine {
            cpus: 1,
            reboot: true,
            nvme: false,
            ahci: false,
            xhci: false,
            net: false,
            gpu: false,
            input: false,
        },
        input: &[],
    },
];

fn images(opts: &Opts) -> Result<Vec<PathBuf>, String> {
    let config = match &opts.config {
        Some(p) => fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?,
        None if opts.gefs => format!("{CONFIG}root=gefs\n"),
        None => CONFIG.to_string(),
    };
    let built = build(opts)?;
    if opts.split_parts {
        let mut results = Vec::new();
        for b in &built {
            let contents = image::Contents {
                loader: &b.loader,
                kernel: &b.kernel,
                archive: &b.archive,
                config: &config,
            };
            let (esp, gfs) = image::write_split_parts(b.arch, &contents, &b.files, &build_dir(b.arch))?;
            println!("xtask: wrote {} and {}", esp.display(), gfs.display());
            results.push(esp);
        }
        Ok(results)
    } else if opts.gefs {
        write_gefs_images(&built, "planr-gefs.img", &config)
    } else {
        write_images(&built, "planr.img", &config)
    }
}

fn run_deploy(opts: &Opts) -> Result<(), String> {
    let machine_name = opts.machine.as_deref().ok_or("deploy requires --machine x870e|opi6p")?;
    let m = deploy::lookup_machine(machine_name)?;
    // Always a release build: a debug kernel's AML interpreter frames overflow
    // the 64 KiB kernel stack on the X870E's DSDT (docs/HARDWARE.md).
    let build_opts = Opts {
        arches: vec![m.arch],
        release: true,
        ..opts.clone()
    };
    let built = build(&build_opts)?.remove(0);
    let config = match &opts.config {
        Some(p) => fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?,
        None => String::from(CONFIG),
    };
    let gefs_img = if opts.gefs {
        let contents = image::Contents {
            loader: &built.loader,
            kernel: &built.kernel,
            archive: &built.archive,
            config: &config,
        };
        let (_, gfs) = image::write_split_parts(built.arch, &contents, &built.files, &build_dir(built.arch))?;
        Some(gfs)
    } else {
        None
    };
    let dopts = deploy::DeployOpts {
        host: opts.host.clone(),
        one_shot: opts.one_shot,
        flash_gefs: opts.gefs,
        dry_run: opts.dry_run,
        reboot: opts.reboot,
    };
    deploy::run(
        &dopts,
        m,
        &built.loader,
        &built.kernel,
        &built.archive,
        &config,
        gefs_img.as_deref(),
    )
}

fn write_gefs_images(built: &[Built], name: &str, config: &str) -> Result<Vec<PathBuf>, String> {
    built
        .iter()
        .map(|b| {
            let out = build_dir(b.arch).join(name);
            let contents = image::Contents {
                loader: &b.loader,
                kernel: &b.kernel,
                archive: &b.archive,
                config,
            };
            image::write_gefs(b.arch, &contents, &b.files, &out)?;
            println!("xtask: wrote {} (persistent gefs root)", out.display());
            Ok(out)
        })
        .collect()
}

fn write_images(built: &[Built], name: &str, config: &str) -> Result<Vec<PathBuf>, String> {
    built
        .iter()
        .map(|b| {
            let out = build_dir(b.arch).join(name);
            let contents = image::Contents {
                loader: &b.loader,
                kernel: &b.kernel,
                archive: &b.archive,
                config,
            };
            image::write(b.arch, &contents, &out)?;
            println!("xtask: wrote {}", out.display());
            Ok(out)
        })
        .collect()
}

/// Crates with host unit tests (everything except the bare-metal binaries).
const HOST_TESTED: &[&str] = &[
    "ninep", "abi", "acpi", "auth", "awk", "bootarc", "bootinfo", "devtree", "diff", "dossrv", "draw", "elf", "fat",
    "fbtext", "flate", "frames", "gefs", "gefs_cmd", "gpt", "grep", "heap", "ksyms", "logring", "memdraw", "mk", "ndb",
    "net", "plumb", "r", "rc", "regexp", "regs", "rge", "rterm", "sam", "sec", "tar", "ttf", "uefi", "xtask",
];

fn with_packages(c: &mut Command, packages: &[&str]) {
    for p in packages {
        c.args(["-p", p]);
    }
}

fn host_tests() -> Result<(), String> {
    let mut c = cargo();
    c.args(["test", "-q"]);
    with_packages(&mut c, HOST_TESTED);
    sh(c)
}

/// Boot 1 input for the persistent `gefs` root exit test (`gefs-real`):
/// writes `/usr/eve/persist.txt`, takes a `p4snap` snapshot, overwrites the
/// file, mounts the FAT32 ESP with `dossrv`, verifies `#S` storage units and
/// `qemu-xhci` USB HID keyboard, and halts cleanly via ACPI `_S5` / PSCI.
const GEFS_REAL_BOOT1_INPUT: &[qemu::Typed] = &[
    qemu::Typed {
        after: "init: starting /bin/rc",
        send: b"echo survived-reboot >/usr/eve/persist.txt && echo p4-wrote-^1\r",
    },
    qemu::Typed {
        after: "p4-wrote-1",
        send: b"mount -c /srv/boot /n/adm adm && echo snap main p4snap >/n/adm/ctl && echo after-snap >/usr/eve/persist.txt && echo sync >/n/adm/ctl && unmount /n/adm && echo p4-snap-^ok\r",
    },
    qemu::Typed {
        after: "p4-snap-ok",
        send: b"dossrv -f /dev/sdF0/esp -m /n/esp && grep -s 'root=gefs' /n/esp/planr/plan9.ini && unmount /n/esp && echo p4-esp-^ok\r",
    },
    qemu::Typed {
        after: "p4-esp-ok",
        send: b"ls /dev/sdF0/fs /dev/sdN0/data /dev/sdE0/data >/dev/null && usb/usbd -l && echo p4-hw-^ok\r",
    },
    qemu::Typed {
        after: "p4-hw-ok",
        send: b"echo halt >/dev/reboot\r",
    },
];

/// Boot 2 input for `gefs-real` (same persistent disk image after reboot):
/// verifies the persisted file, verifies the `dump` snapshot tree retains the
/// pre-overwrite contents, runs `gefs -c` live inside Plan R, and halts.
const GEFS_REAL_BOOT2_INPUT: &[qemu::Typed] = &[
    qemu::Typed {
        after: "init: starting /bin/rc",
        send: b"echo persist-^`{cat /usr/eve/persist.txt}\r",
    },
    qemu::Typed {
        after: "persist-after-snap",
        send:
            b"mount /srv/boot /n/dump dump && echo dump-^`{cat /n/dump/p4snap/usr/eve/persist.txt} && unmount /n/dump\r",
    },
    qemu::Typed {
        after: "dump-survived-reboot",
        send: b"gefs -c -f /dev/sdF0/fs && echo p4-check-^ok\r",
    },
    qemu::Typed {
        after: "p4-check-ok",
        send: b"echo halt >/dev/reboot\r",
    },
];

fn run_gefs_real_test(built: &[Built], timeout: u64, failed: &mut Vec<String>) -> Result<(), String> {
    const CONFIG_GEFS: &str = "# Plan R persistent gefs root exit test\nroot=gefs\n";
    let imgs = write_gefs_images(built, "planr-gefs-real.img", CONFIG_GEFS)?;
    for (b, img) in built.iter().zip(&imgs) {
        let arch = b.arch;
        let profile = &arch.profiles()[0];
        let name = format!("{arch}/{} gefs-real", profile.name);
        let boot1_expect: Expect = match arch {
            Arch::Amd64 => Expect::Halt(&[
                "boot: mounted gefs root from /dev/sdF0/fs",
                "p4-wrote-1",
                "p4-snap-ok",
                "p4-esp-ok",
                "p4-hw-ok",
                "acpi: S5 power-off",
            ]),
            Arch::Arm64 => Expect::Halt(&[
                "boot: mounted gefs root from /dev/sdF0/fs",
                "p4-wrote-1",
                "p4-snap-ok",
                "p4-esp-ok",
                "p4-hw-ok",
            ]),
        };
        let boot2_expect: Expect = match arch {
            Arch::Amd64 => Expect::Halt(&[
                "boot: mounted gefs root from /dev/sdF0/fs",
                "persist-after-snap",
                "dump-survived-reboot",
                "gefs: /dev/sdF0/fs: ok",
                "p4-check-ok",
                "acpi: S5 power-off",
            ]),
            Arch::Arm64 => Expect::Halt(&[
                "boot: mounted gefs root from /dev/sdF0/fs",
                "persist-after-snap",
                "dump-survived-reboot",
                "gefs: /dev/sdF0/fs: ok",
                "p4-check-ok",
            ]),
        };
        let step = qemu::run_test(
            arch,
            profile,
            "gefs-real-boot1",
            img,
            FOUR_CPUS_STORAGE,
            &boot1_expect,
            GEFS_REAL_BOOT1_INPUT,
            timeout,
        )
        .and_then(|()| image::verify_gefs_after_boot(img))
        .and_then(|()| {
            qemu::run_test(
                arch,
                profile,
                "gefs-real-boot2",
                img,
                FOUR_CPUS_STORAGE,
                &boot2_expect,
                GEFS_REAL_BOOT2_INPUT,
                timeout,
            )
        });
        match step {
            Ok(()) => println!("xtask: {name} test: PASS"),
            Err(e) => {
                println!("xtask: {name} test: FAIL: {e}");
                failed.push(name);
            }
        }
    }
    Ok(())
}

fn alloc_host_port() -> Result<u16, String> {
    let l = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind port: {e}"))?;
    Ok(l.local_addr().map_err(|e| format!("local_addr: {e}"))?.port())
}

/// P5 exit test 1: Plan R `#a/tls` `tlssrv` <-> host `OpenSSL s_client` AND
/// Plan R `cpu -R` <-> host `tools/rterm` (with `/mnt/term` export & `#¤` chuid).
#[allow(clippy::too_many_lines)]
fn run_tls_interop_test(built: &[Built], timeout: u64, failed: &mut Vec<String>) -> Result<(), String> {
    const CONFIG_REAL: &str = "# Plan R P5 tls-interop test\n";
    let mut build_rterm = cargo();
    build_rterm.args(["build", "-q", "-p", "rterm"]);
    sh(build_rterm)?;
    let rterm_bin = root().join("target/debug/rterm");
    let imgs = write_images(built, "planr-tls-interop.img", CONFIG_REAL)?;
    for (b, img) in built.iter().zip(&imgs) {
        let arch = b.arch;
        let profile = &arch.profiles()[0];
        let name = format!("{arch}/{} tls-interop", profile.name);
        let step = (|| -> Result<(), String> {
            let tls_port = alloc_host_port()?;
            let cpu_port = alloc_host_port()?;
            let net = qemu::NetMode::UserHostFwd {
                forwards: vec![(tls_port, 8443), (cpu_port, 17019)],
            };
            let m = qemu::Machine {
                cpus: qemu::CPUS,
                reboot: false,
                nvme: false,
                ahci: false,
                xhci: false,
                net: true,
                gpu: false,
                input: false,
            };
            let mut vm = qemu::VmSession::spawn(arch, profile, "tls-interop", img, m, &net)?;
            vm.wait_for("init: starting /bin/rc", timeout)?;
            vm.send(b"ramfs && ip/ipconfig && echo p5-^ip-ok\r")?;
            vm.wait_for("p5-ip-ok", timeout)?;
            vm.send(b"tlssrv -1 -e -a 'tcp!*!8443' &\r")?;
            vm.send(b"cpu -R -1 -a 'tcp!*!17019' -u alice -p planr &\r")?;
            vm.send(b"sleep 0.5 && echo p5-^tls-ready\r")?;
            vm.wait_for("p5-tls-ready", timeout)?;

            // 1. Host OpenSSL s_client (TLS 1.3) <-> Plan R guest tlssrv over #a/tls
            let mut ossl = Command::new("openssl")
                .args([
                    "s_client",
                    "-connect",
                    &format!("127.0.0.1:{tls_port}"),
                    "-tls1_3",
                    "-quiet",
                ])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .map_err(|e| format!("spawn openssl s_client: {e}"))?;
            let mut sin = ossl.stdin.take().expect("stdin");
            let sout = ossl.stdout.take().expect("stdout");
            let (tx_out, rx_out) = std::sync::mpsc::channel::<String>();
            let reader = std::thread::spawn(move || {
                use std::io::BufRead as _;
                let mut r = std::io::BufReader::new(sout);
                let mut line = String::new();
                if r.read_line(&mut line).is_ok() {
                    let _ = tx_out.send(line);
                }
            });
            {
                use std::io::Write as _;
                sin.write_all(b"hello-planr-devtls\n")
                    .and_then(|()| sin.flush())
                    .map_err(|e| format!("write openssl stdin: {e}"))?;
            }
            let Ok(got_line) = rx_out.recv_timeout(std::time::Duration::from_secs(10)) else {
                drop(sin);
                let _ = ossl.kill();
                let out = ossl.wait_with_output().ok();
                let _ = reader.join();
                return Err(format!(
                    "openssl s_client timed out waiting for echo: stderr={:?}",
                    out.as_ref().map(|o| String::from_utf8_lossy(&o.stderr).into_owned())
                ));
            };
            drop(sin);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                match ossl.try_wait().map_err(|e| format!("try_wait openssl: {e}"))? {
                    Some(_) => break,
                    None if std::time::Instant::now() >= deadline => {
                        let _ = ossl.kill();
                        break;
                    }
                    None => std::thread::sleep(std::time::Duration::from_millis(50)),
                }
            }
            let out = ossl
                .wait_with_output()
                .map_err(|e| format!("wait openssl s_client: {e}"))?;
            let _ = reader.join();
            if !got_line.contains("hello-planr-devtls") {
                return Err(format!(
                    "openssl s_client did not receive echo: got={got_line:?} stderr={}",
                    String::from_utf8_lossy(&out.stderr)
                ));
            }
            println!("[{arch}:tls-interop] openssl s_client <-> Plan R #a/tls: ok");

            // 2. Host tools/rterm <-> Plan R cpu -R with /mnt/term host export & chuid
            let export_dir = std::env::temp_dir().join(format!("planr-rterm-export-{arch}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&export_dir);
            fs::create_dir_all(&export_dir).map_err(|e| format!("mkdir export_dir: {e}"))?;
            fs::write(export_dir.join("hostfile.txt"), b"from-host-rterm\n")
                .map_err(|e| format!("write hostfile: {e}"))?;

            let rterm_out = Command::new(&rterm_bin)
                .args([
                    "-h",
                    &format!("127.0.0.1:{cpu_port}"),
                    "-u",
                    "alice",
                    "-p",
                    "planr",
                    "-e",
                    export_dir.to_str().expect("utf8 path"),
                    "-c",
                    "cat /mnt/term/hostfile.txt; cat /dev/user",
                ])
                .output()
                .map_err(|e| format!("run rterm: {e}"))?;
            let _ = fs::remove_dir_all(&export_dir);
            let r_stdout = String::from_utf8_lossy(&rterm_out.stdout);
            if !rterm_out.status.success() || !r_stdout.contains("from-host-rterm") || !r_stdout.contains("alice") {
                return Err(format!(
                    "rterm failed ({}): stdout={r_stdout:?} stderr={}",
                    rterm_out.status,
                    String::from_utf8_lossy(&rterm_out.stderr)
                ));
            }
            println!("[{arch}:tls-interop] host rterm <-> Plan R cpu (/mnt/term + chuid alice): ok");

            vm.halt_and_wait(30);
            Ok(())
        })();
        match step {
            Ok(()) => println!("xtask: {name} test: PASS"),
            Err(e) => {
                println!("xtask: {name} test: FAIL: {e}");
                failed.push(name);
            }
        }
    }
    Ok(())
}

/// P5 exit test 2: Two Plan R QEMU VMs connected by a hermetic virtual L2
/// Ethernet link (`-netdev stream` Unix socket), verifying IPv4/IPv6 ping,
/// `import` of remote `/net` over TLS 1.3, and `cpu -h` with `/mnt/term` + `#¤` chuid.
fn run_net_two_vm_test(built: &[Built], timeout: u64, failed: &mut Vec<String>) -> Result<(), String> {
    const CONFIG_REAL: &str = "# Plan R P5 net-two-vm test\n";
    let imgs = write_images(built, "planr-net-two-vm.img", CONFIG_REAL)?;
    for (b, img) in built.iter().zip(&imgs) {
        let arch = b.arch;
        let profile = &arch.profiles()[0];
        let name = format!("{arch}/{} net-two-vm", profile.name);
        let step = (|| -> Result<(), String> {
            let sock = build_dir(arch).join("two-vm-eth.sock");
            let _ = fs::remove_file(&sock);
            let m = qemu::Machine {
                cpus: 2,
                reboot: false,
                nvme: false,
                ahci: false,
                xhci: false,
                net: true,
                gpu: false,
                input: false,
            };

            let net_srv = qemu::NetMode::StreamServer {
                sock: sock.clone(),
                mac: String::from("52:54:00:12:34:01"),
            };
            let mut srv_vm = qemu::VmSession::spawn(arch, profile, "vm-srv", img, m, &net_srv)?;

            // Wait for QEMU's Unix listening socket to appear before starting vm-cli.
            for _ in 0..80 {
                if sock.exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            if !sock.exists() {
                return Err(format!("stream socket {} never appeared", sock.display()));
            }

            let net_cli = qemu::NetMode::StreamClient {
                sock: sock.clone(),
                mac: String::from("52:54:00:12:34:02"),
            };
            let mut cli_vm = qemu::VmSession::spawn(arch, profile, "vm-cli", img, m, &net_cli)?;

            srv_vm.wait_for("init: starting /bin/rc", timeout)?;
            srv_vm.send(
                b"ramfs && ip/ipconfig ether /net/ether0 10.10.0.1 255.255.255.0 && ip/ipconfig ether /net/ether0 add fd00::1/64 && echo from-vm-server >/tmp/srvfile && echo vm-^net-ok\r",
            )?;
            srv_vm.wait_for("vm-net-ok", timeout)?;
            srv_vm.send(b"exportfs -1 -r / -a 'tcp!*!17007' -p planr &\r")?;
            srv_vm.send(b"cpu -R -1 -a 'tcp!*!17019' -u alice -p planr &\r")?;
            srv_vm.send(b"sleep 0.5 && echo vm-^srv-ready\r")?;
            srv_vm.wait_for("vm-srv-ready", timeout)?;

            cli_vm.wait_for("init: starting /bin/rc", timeout)?;
            cli_vm.send(
                b"ramfs && ip/ipconfig ether /net/ether0 10.10.0.2 255.255.255.0 && ip/ipconfig ether /net/ether0 add fd00::2/64 && ip/ping -q -n 2 -i 50 10.10.0.1 && ip/ping -q -n 2 -i 50 fd00::1 && echo p5-^ping-ok\r",
            )?;
            cli_vm.wait_for("p5-ping-ok", timeout)?;

            cli_vm.send(
                b"mkdir -p /tmp/rnet && import -p planr 'tcp!10.10.0.1!17007' /net /tmp/rnet && grep -s 10.10.0.1 /tmp/rnet/ipifc/1/status && unmount /tmp/rnet && echo p5-^import-net-ok\r",
            )?;
            cli_vm.wait_for("p5-import-net-ok", timeout)?;

            cli_vm.send(
                b"echo from-vm-client >/tmp/cfile && got=`{cpu -h 10.10.0.1 -u alice -p planr -c 'cat /mnt/term/tmp/cfile; cat /tmp/srvfile; cat /dev/user'} && ~ $\"got 'from-vm-client from-vm-server alice' && echo p5-^two-vm-ok\r",
            )?;
            cli_vm.wait_for("p5-two-vm-ok", timeout)?;

            cli_vm.halt_and_wait(30);
            srv_vm.halt_and_wait(30);
            let _ = fs::remove_file(&sock);
            Ok(())
        })();
        match step {
            Ok(()) => println!("xtask: {name} test: PASS"),
            Err(e) => {
                println!("xtask: {name} test: FAIL: {e}");
                failed.push(name);
            }
        }
    }
    Ok(())
}

/// P6 exit test: Full `rio` graphical desktop in QEMU (`virtio-gpu-pci` +
/// `virtio-keyboard-pci` + `virtio-tablet-pci`) running `plumber`, `acme`,
/// `winwatch`, `rc`, and `sam -d`, verified via QMP `screendump` golden PNG
/// comparison plus host `rterm --headless-gui` remote `/mnt/term/dev/draw`.
#[allow(clippy::too_many_lines)]
fn run_gui_rio_test(built: &[Built], timeout: u64, failed: &mut Vec<String>) -> Result<(), String> {
    const CONFIG_GUI: &str = "# Plan R P6 gui-rio exit test\n";
    let mut build_rterm = cargo();
    build_rterm.args(["build", "-q", "-p", "rterm"]);
    sh(build_rterm)?;
    let rterm_bin = root().join("target/debug/rterm");
    let golden_png = root().join("oracle/screenshots/p6-rio-acme.png");
    let imgs = write_images(built, "planr-gui-rio.img", CONFIG_GUI)?;

    for (b, img) in built.iter().zip(&imgs) {
        let arch = b.arch;
        let profile = &arch.profiles()[0];
        let name = format!("{arch}/{} gui-rio", profile.name);
        let step = (|| -> Result<(), String> {
            let cpu_port = alloc_host_port()?;
            let net = qemu::NetMode::UserHostFwd {
                forwards: vec![(cpu_port, 17019)],
            };
            let m = qemu::Machine {
                cpus: qemu::CPUS,
                reboot: false,
                nvme: false,
                ahci: false,
                xhci: false,
                net: true,
                gpu: true,
                input: true,
            };
            let bdir = build_dir(arch);
            let qmp_sock = bdir.join("qmp-gui-rio.sock");
            let actual_ppm = bdir.join("p6-actual.ppm");
            let actual_png = bdir.join("p6-actual.png");
            let diff_png = bdir.join("p6-diff.png");
            let rterm_png = bdir.join("rterm-remote.png");
            let _ = fs::remove_file(&actual_ppm);
            let _ = fs::remove_file(&actual_png);
            let _ = fs::remove_file(&diff_png);
            let _ = fs::remove_file(&rterm_png);

            let mut vm = qemu::VmSession::spawn_with_qmp(arch, profile, "gui-rio", img, m, &net, Some(&qmp_sock))?;
            vm.wait_for("init: starting /bin/rc", timeout)?;

            // Start ramfs, network, plumber, and rio running the deterministic P6 test script.
            vm.send(b"ramfs && ip/ipconfig && echo p6-^ip-ok\r")?;
            vm.wait_for("p6-ip-ok", timeout)?;
            vm.send(b"plumber && echo p6-^plumber-ok\r")?;
            vm.wait_for("p6-plumber-ok", timeout)?;
            vm.send(b"rio -i /sys/test/p6-desktop &\r")?;
            vm.wait_for("p6-plumb-acme-ok", timeout)?;
            vm.wait_for("p6-acme-edit-ok", timeout)?;
            vm.wait_for("p6-sam-ok", timeout)?;
            vm.wait_for("p6-desktop-ready", timeout)?;

            // Connect QMP, move virtio-tablet cursor to deterministic (512, 384), and capture virtio-gpu scanout.
            let mut qmp = qmp::QmpClient::connect(&qmp_sock, std::time::Duration::from_secs(10))?;
            qmp.move_abs_mouse(512, 384, 1024, 768)?;
            std::thread::sleep(std::time::Duration::from_millis(300));
            qmp.screendump(&actual_ppm, Some("gpu0"))?;
            qmp::verify_screenshot(&actual_ppm, &golden_png, &actual_png, &diff_png)?;
            println!("[{arch}:gui-rio] QMP virtio-gpu golden PNG match: ok");

            // Verify host `tools/rterm --headless-gui` serving `/mnt/term/dev/draw` to Plan R `cpu -R`.
            vm.send(b"cpu -R -1 -a 'tcp!*!17019' -u eve -p planr &\r")?;
            vm.send(b"sleep 0.5 && echo p6-^cpu-ready\r")?;
            vm.wait_for("p6-cpu-ready", timeout)?;

            let rterm_out = Command::new(&rterm_bin)
                .args([
                    "-h",
                    &format!("127.0.0.1:{cpu_port}"),
                    "-u",
                    "eve",
                    "-p",
                    "planr",
                    "--headless-gui",
                    rterm_png.to_str().expect("utf8 path"),
                    "--size",
                    "256x192",
                    "-c",
                    "bind -b /mnt/term/dev /dev && tdraw && echo p6-rterm-tdraw-ok",
                ])
                .output()
                .map_err(|e| format!("run rterm --headless-gui: {e}"))?;
            let r_stdout = String::from_utf8_lossy(&rterm_out.stdout);
            if !rterm_out.status.success() || !r_stdout.contains("p6-rterm-tdraw-ok") {
                return Err(format!(
                    "rterm --headless-gui failed ({}): stdout={r_stdout:?} stderr={}",
                    rterm_out.status,
                    String::from_utf8_lossy(&rterm_out.stderr)
                ));
            }
            let r_bytes = fs::read(&rterm_png).map_err(|e| format!("read {}: {e}", rterm_png.display()))?;
            let r_img = memdraw::decode_png(&r_bytes).map_err(|e| format!("decode rterm PNG: {e:?}"))?;
            let blue = r_img.get_pixel(2, 2);
            let blend = r_img.get_pixel(12, 12);
            if (blue.r, blue.g, blue.b) != (0, 0, 255) || blend.r < 110 || blend.b < 110 {
                return Err(format!(
                    "rterm remote draw pixel check failed: (2,2)={blue:?} (12,12)={blend:?}"
                ));
            }
            println!("[{arch}:gui-rio] host rterm --headless-gui remote /mnt/term/dev/draw: ok");

            vm.halt_and_wait(30);
            let _ = fs::remove_file(&qmp_sock);
            Ok(())
        })();
        match step {
            Ok(()) => println!("xtask: {name} test: PASS"),
            Err(e) => {
                println!("xtask: {name} test: FAIL: {e}");
                failed.push(name);
            }
        }
    }
    Ok(())
}

/// Boots the desktop with a pointer and works rio's button-3 menu with injected events: the
/// menu must open, and choosing New and sweeping a rectangle must make a window.
#[allow(clippy::too_many_lines)]
fn run_rio_menu_test(built: &[Built], timeout: u64, failed: &mut Vec<String>) -> Result<(), String> {
    const CONFIG: &str = "# Plan R rio menu test\n";
    let imgs = write_images(built, "planr-rio-menu.img", CONFIG)?;
    for (b, img) in built.iter().zip(&imgs) {
        let arch = b.arch;
        let profile = &arch.profiles()[0];
        let name = format!("{arch}/{} rio-menu", profile.name);
        let step = (|| -> Result<(), String> {
            let m = qemu::Machine {
                cpus: qemu::CPUS,
                reboot: false,
                nvme: false,
                ahci: false,
                xhci: false,
                net: false,
                gpu: true,
                input: true,
            };
            let bdir = build_dir(arch);
            let qmp_sock = bdir.join("qmp-rio-menu.sock");
            let _ = fs::remove_file(&qmp_sock);
            let mut vm = qemu::VmSession::spawn_with_qmp(
                arch,
                profile,
                "rio-menu",
                img,
                m,
                &qemu::NetMode::None,
                Some(&qmp_sock),
            )?;
            vm.wait_for("init: starting /bin/rc", timeout)?;
            vm.send(b"rio -i /sys/test/rio-menu &\r")?;
            vm.wait_for("rio-menu-ready", timeout)?;
            let mut qmp = qmp::QmpClient::connect(&qmp_sock, std::time::Duration::from_secs(10))?;
            let pause = |ms| std::thread::sleep(std::time::Duration::from_millis(ms));
            let at = |qmp: &mut qmp::QmpClient, x, y| qmp.move_abs_mouse(x, y, 1024, 768);
            pause(500);
            // Open the menu on the bare desktop, shot while it is up; New is under the pointer.
            at(&mut qmp, 400, 300)?;
            pause(200);
            qmp.mouse_button("right", true)?;
            pause(400);
            qmp.screendump(&bdir.join("rio-menu-open.ppm"), Some("gpu0"))?;
            qmp.mouse_button("right", false)?;
            pause(400);
            // Sweep the new window with button 3.
            at(&mut qmp, 300, 200)?;
            pause(200);
            qmp.mouse_button("right", true)?;
            pause(200);
            at(&mut qmp, 500, 350)?;
            pause(200);
            at(&mut qmp, 700, 500)?;
            pause(200);
            qmp.mouse_button("right", false)?;
            pause(600);
            qmp.screendump(&bdir.join("rio-menu-after.ppm"), Some("gpu0"))?;
            vm.wait_for("rio-menu-new-ok", 20)?;
            // Menu item k is 21 px below item 0, which opens under the pointer.
            // Brisk, like a hand, not the 200 ms steps above.
            let item = |qmp: &mut qmp::QmpClient, x: i32, y: i32, k: i32| -> Result<(), String> {
                at(qmp, x, y)?;
                pause(60);
                qmp.mouse_button("right", true)?;
                pause(60);
                at(qmp, x, y + 21 * k)?;
                pause(60);
                qmp.mouse_button("right", false)?;
                pause(60);
                Ok(())
            };
            // Button 3 click (press and release) at a point.
            let click3 = |qmp: &mut qmp::QmpClient, x: i32, y: i32| -> Result<(), String> {
                at(qmp, x, y)?;
                pause(60);
                qmp.mouse_button("right", true)?;
                pause(60);
                qmp.mouse_button("right", false)?;
                pause(60);
                Ok(())
            };
            // Delete, picking the window at its middle.
            item(&mut qmp, 850, 150, 3)?;
            click3(&mut qmp, 500, 350)?;
            vm.wait_for("rio-menu-delete-ok", 20)?;
            // A new window at (300,200)-(700,500), then Move it to (100,100).
            item(&mut qmp, 850, 150, 0)?;
            at(&mut qmp, 300, 200)?;
            pause(200);
            qmp.mouse_button("right", true)?;
            pause(200);
            at(&mut qmp, 700, 500)?;
            pause(200);
            qmp.mouse_button("right", false)?;
            pause(600);
            vm.wait_for("rio-menu-new2-placed-ok", 20)?;
            item(&mut qmp, 850, 150, 2)?;
            // Grabbed at (500,350), 200 right and 150 below its corner; let go at (300,250).
            at(&mut qmp, 500, 350)?;
            pause(100);
            qmp.mouse_button("right", true)?;
            pause(100);
            at(&mut qmp, 400, 300)?;
            pause(100);
            at(&mut qmp, 300, 250)?;
            pause(100);
            qmp.mouse_button("right", false)?;
            pause(400);
            vm.wait_for("rio-menu-move-ok", 20)?;
            // Resize it to (600,400)-(900,700).
            item(&mut qmp, 850, 150, 1)?;
            click3(&mut qmp, 200, 200)?;
            at(&mut qmp, 600, 400)?;
            pause(200);
            qmp.mouse_button("right", true)?;
            pause(200);
            at(&mut qmp, 900, 700)?;
            pause(200);
            qmp.mouse_button("right", false)?;
            pause(600);
            vm.wait_for("rio-menu-resize-ok", 20)?;
            // Hide it.
            item(&mut qmp, 850, 100, 4)?;
            click3(&mut qmp, 750, 550)?;
            vm.wait_for("rio-menu-hide-ok", 20)?;
            vm.wait_for("rio-menu-exit-ok", 30)?;
            vm.wait_for("rio-menu-hangup-ok", 30)?;
            vm.halt_and_wait(30);
            let _ = fs::remove_file(&qmp_sock);
            Ok(())
        })();
        match step {
            Ok(()) => println!("xtask: {name} test: PASS"),
            Err(e) => {
                println!("xtask: {name} test: FAIL: {e}");
                failed.push(name);
            }
        }
    }
    Ok(())
}

/// Stages `BOOT{X64,AA64}.EFI`, `planr/{kernel,boot.arc,plan9.ini}`, and
/// per-arch `planr/<arch>/{kernel,boot.arc,plan9.ini}` into `dir`.
fn stage_tftp_dir(built: &[Built], config: &str, dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir.join("planr")).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    for b in built {
        fs::copy(&b.loader, dir.join(b.arch.boot_file())).map_err(|e| format!("copy loader: {e}"))?;
        let arch_dir = dir.join("planr").join(b.arch.name());
        fs::create_dir_all(&arch_dir).map_err(|e| format!("mkdir {}: {e}", arch_dir.display()))?;
        fs::copy(&b.kernel, arch_dir.join("kernel")).map_err(|e| format!("copy kernel: {e}"))?;
        fs::copy(&b.archive, arch_dir.join("boot.arc")).map_err(|e| format!("copy archive: {e}"))?;
        fs::write(arch_dir.join("plan9.ini"), config).map_err(|e| format!("write plan9.ini: {e}"))?;
    }
    if let [single] = built {
        let top = dir.join("planr");
        fs::copy(&single.kernel, top.join("kernel")).map_err(|e| format!("copy kernel: {e}"))?;
        fs::copy(&single.archive, top.join("boot.arc")).map_err(|e| format!("copy archive: {e}"))?;
        fs::write(top.join("plan9.ini"), config).map_err(|e| format!("write plan9.ini: {e}"))?;
    }
    Ok(())
}

fn serve_netboot(opts: &Opts) -> Result<(), String> {
    let built = build(opts)?;
    let config = match &opts.config {
        Some(path) => fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?,
        None => String::from(CONFIG),
    };
    let dir = root().join("build/tftp");
    stage_tftp_dir(&built, &config, &dir)?;
    println!("xtask: staged TFTP root in {}", dir.display());
    netboot::serve(&dir, &opts.bind)
}

const NETBOOT_INPUT: &[qemu::Typed] = &[qemu::Typed {
    after: "init: starting /bin/rc",
    send: b"echo p7-netboot-^ok && echo halt >/dev/reboot\r",
}];

/// USB hot-plug CI test via QMP (`device_add` / `device_del` / `input-send-event`):
/// verifies root-port hot-plug + live HID mouse movement into `/dev/mousein`,
/// root-port hot-unplug + `usb/kb -m` exit, USB hub + downstream mouse hot-plug
/// and live movement, recursive hub teardown on unplug, and hardware slot reuse
/// on re-plug.
#[allow(clippy::too_many_lines)]
fn run_usb_hotplug_test(built: &[Built], timeout: u64, failed: &mut Vec<String>) -> Result<(), String> {
    const CONFIG_USB_HP: &str = "# Plan R USB hot-plug CI test\n";
    let imgs = write_images(built, "planr-usb-hotplug.img", CONFIG_USB_HP)?;

    for (b, img) in built.iter().zip(&imgs) {
        let arch = b.arch;
        let profile = &arch.profiles()[0];
        let name = format!("{arch}/{} usb-hotplug", profile.name);
        let step = (|| -> Result<(), String> {
            let m = qemu::Machine {
                cpus: qemu::CPUS,
                reboot: false,
                nvme: false,
                ahci: false,
                xhci: true,
                net: false,
                gpu: false,
                input: false,
            };
            let bdir = build_dir(arch);
            let qmp_sock = bdir.join("qmp-usb-hotplug.sock");
            let mut vm = qemu::VmSession::spawn_with_qmp(
                arch,
                profile,
                "usb-hotplug",
                img,
                m,
                &qemu::NetMode::None,
                Some(&qmp_sock),
            )?;
            vm.wait_for("init: starting /bin/rc", timeout)?;

            let mut qmp = qmp::QmpClient::connect(&qmp_sock, std::time::Duration::from_secs(10))?;

            // Start usbd (enumerates initial usb-kbd synchronously, then forks hot-plug daemon).
            vm.send(b"usb/usbd && echo hp-usbd-^ready\r")?;
            vm.wait_for("hp-usbd-ready", timeout)?;

            // Verify initial keyboard is present and no mouse or `kb -m` exists yet.
            vm.send(
                b"if(usb/usbd -l | grep -s 03/01/01 && ! { usb/usbd -l | grep -s 03/01/02 } && ! { ps -a | grep -s '[k]b -m' }) echo hp-init-^ok\r",
            )?;
            vm.wait_for("hp-init-ok", timeout)?;

            // 1. Hot-plug a USB mouse onto the root xHCI bus and verify live input.
            qmp.device_add("usb-mouse", "hotmouse", "xhci0.0", None)?;
            vm.wait_for("class=03/01/02", timeout)?;
            vm.send(
                b"done=0; for(i in 1 2 3 4 5 6 7 8 9 10){ if(~ $done 0){ if(usb/usbd -l | grep -s 03/01/02 && ps -a | grep -s '[k]b -m'){ done=1; echo 'A 100 100 0' >/dev/mousein; echo hp-plug-^ok }; if not sleep 0.2 } }\r",
            )?;
            vm.wait_for("hp-plug-ok", timeout)?;
            qmp.move_rel_mouse(25, 15)?;
            vm.send(
                b"done=0; for(i in 1 2 3 4 5 6 7 8 9 10){ if(~ $done 0){ got=`{cat /dev/mousein}; if(~ $got(2) 125 && ~ $got(3) 115){ done=1; echo hp-move-^ok }; if not sleep 0.2 } }\r",
            )?;
            vm.wait_for("hp-move-ok", timeout)?;

            // 2. Hot-unplug the mouse and verify endpoints vanish, `kb -m` exits, and kbd survives.
            qmp.device_del("hotmouse")?;
            vm.send(
                b"done=0; for(i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15){ if(~ $done 0){ if(! { usb/usbd -l | grep -s 03/01/02 } && ! { ps -a | grep -s '[k]b -m' } && { usb/usbd -l | grep -s 03/01/01 }){ done=1; echo hp-unplug-^ok }; if not sleep 0.2 } }\r",
            )?;
            vm.wait_for("hp-unplug-ok", timeout)?;

            // 3. Hot-plug a USB hub on root port 3, then a USB mouse on port 3.1 behind the hub, and verify live input.
            qmp.device_add("usb-hub", "hothub", "xhci0.0", Some("3"))?;
            vm.wait_for("class=09/", timeout)?;
            qmp.device_add("usb-mouse", "hubmouse", "xhci0.0", Some("3.1"))?;
            vm.wait_for("class=03/01/02", timeout)?;
            vm.send(
                b"done=0; for(i in 1 2 3 4 5 6 7 8 9 10){ if(~ $done 0){ if(usb/usbd -l | grep -s 'class=09/' && usb/usbd -l | grep -s 03/01/02 && ps -a | grep -s '[k]b -m'){ done=1; echo 'A 200 200 0' >/dev/mousein; echo hp-hub-plug-^ok }; if not sleep 0.2 } }\r",
            )?;
            vm.wait_for("hp-hub-plug-ok", timeout)?;
            qmp.move_rel_mouse(-30, 20)?;
            vm.send(
                b"done=0; for(i in 1 2 3 4 5 6 7 8 9 10){ if(~ $done 0){ got=`{cat /dev/mousein}; if(~ $got(2) 170 && ~ $got(3) 220){ done=1; echo hp-hub-move-^ok }; if not sleep 0.2 } }\r",
            )?;
            vm.wait_for("hp-hub-move-ok", timeout)?;

            // 4. Hot-unplug the hub while the child mouse is still attached (recursive teardown).
            qmp.device_del("hothub")?;
            vm.send(
                b"done=0; for(i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15){ if(~ $done 0){ if(! { usb/usbd -l | grep -s 'class=09/' } && ! { usb/usbd -l | grep -s 03/01/02 } && ! { ps -a | grep -s '[k]b -m' }){ done=1; echo hp-hub-unplug-^ok }; if not sleep 0.2 } }\r",
            )?;
            vm.wait_for("hp-hub-unplug-ok", timeout)?;

            // 5. Re-plug a mouse to verify freed xHCI hardware slots can be cleanly reused.
            qmp.device_add("usb-mouse", "hotmouse2", "xhci0.0", None)?;
            vm.wait_for("class=03/01/02", timeout)?;
            qmp.device_del("hotmouse2")?;
            vm.send(
                b"done=0; for(i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15){ if(~ $done 0){ if(! { usb/usbd -l | grep -s 03/01/02 } && ! { ps -a | grep -s '[k]b -m' }){ done=1; echo hp-replug-^ok }; if not sleep 0.2 } }\r",
            )?;
            vm.wait_for("hp-replug-ok", timeout)?;

            // 6. The kernel's kept console output (`/dev/kmesg`) says what happened:
            // the xHCI poller's connect/removal lines and the drivers' own.
            vm.send(
                b"if(cat /dev/kmesg | grep -s 'device connected' && cat /dev/kmesg | grep -s 'device removed' && cat /dev/kmesg | grep -s 'usbd: ep.*open_ep' && cat /dev/kmesg | grep -s 'usb/kb: mouse: reading reports') echo hp-kmesg-^ok\r",
            )?;
            vm.wait_for("hp-kmesg-ok", timeout)?;

            vm.halt_and_wait(30);
            let _ = fs::remove_file(&qmp_sock);
            Ok(())
        })();
        match step {
            Ok(()) => println!("xtask: {name} test: PASS"),
            Err(e) => {
                println!("xtask: {name} test: FAIL: {e}");
                failed.push(name);
            }
        }
    }
    Ok(())
}

/// Automated diskless UEFI PXE/TFTP netboot CI test on both `amd64` and `arm64`.
fn run_netboot_test(built: &[Built], timeout: u64, failed: &mut Vec<String>) -> Result<(), String> {
    const CONFIG_NETBOOT: &str = "# Plan R P7 diskless PXE/TFTP netboot test\ntest=cons\n";
    for b in built {
        let arch = b.arch;
        let profile = &arch.profiles()[0];
        let name = format!("{arch}/{} netboot", profile.name);
        let tftp_dir = build_dir(arch).join("tftp-test");
        let _ = fs::remove_dir_all(&tftp_dir);
        stage_tftp_dir(std::slice::from_ref(b), CONFIG_NETBOOT, &tftp_dir)?;
        let expect = Expect::Halt(&[
            "9boot: netboot",
            "9boot: tftp planr/kernel",
            "9boot: tftp planr/boot.arc",
            "p7-netboot-ok",
        ]);
        match qemu::run_pxe_test(
            arch,
            profile,
            "netboot",
            &tftp_dir,
            arch.boot_file(),
            &expect,
            NETBOOT_INPUT,
            timeout,
        ) {
            Ok(()) => println!("xtask: {name} test: PASS"),
            Err(e) => {
                println!("xtask: {name} test: FAIL: {e}");
                failed.push(name);
            }
        }
    }
    Ok(())
}

fn test(opts: &Opts) -> Result<(), String> {
    host_tests()?;
    let built = build(opts)?;
    let mut failed = Vec::new();
    for t in BOOT_TESTS
        .iter()
        .filter(|t| opts.only.as_deref().is_none_or(|n| n == t.name))
    {
        let built: Vec<Built> = built
            .iter()
            .filter(|b| t.only.is_none_or(|a| a == b.arch))
            .cloned()
            .collect();
        let imgs = write_images(&built, &format!("planr-{}.img", t.name), t.config)?;
        for (arch, img) in built.iter().map(|b| b.arch).zip(&imgs) {
            let profiles = if opts.all_profiles && t.every_profile {
                arch.profiles()
            } else {
                &arch.profiles()[..1]
            };
            for profile in profiles {
                let name = format!("{arch}/{} {}", profile.name, t.name);
                match qemu::run_test(arch, profile, t.name, img, t.machine, &t.expect, t.input, opts.timeout) {
                    Ok(()) => println!("xtask: {name} test: PASS"),
                    Err(e) => {
                        println!("xtask: {name} test: FAIL: {e}");
                        failed.push(name);
                    }
                }
            }
        }
    }
    if opts.only.as_deref().is_none_or(|n| n == "gefs-real") {
        run_gefs_real_test(&built, opts.timeout, &mut failed)?;
    }
    if opts.only.as_deref().is_none_or(|n| n == "tls-interop") {
        run_tls_interop_test(&built, opts.timeout, &mut failed)?;
    }
    if opts.only.as_deref().is_none_or(|n| n == "net-two-vm") {
        run_net_two_vm_test(&built, opts.timeout, &mut failed)?;
    }
    if opts.only.as_deref().is_none_or(|n| n == "gui-rio") {
        run_gui_rio_test(&built, opts.timeout, &mut failed)?;
    }
    if opts.only.as_deref().is_none_or(|n| n == "rio-menu") {
        run_rio_menu_test(&built, opts.timeout, &mut failed)?;
    }
    if opts.only.as_deref().is_none_or(|n| n == "usb-hotplug") {
        run_usb_hotplug_test(&built, opts.timeout, &mut failed)?;
    }
    if opts.only.as_deref().is_none_or(|n| n == "netboot") {
        run_netboot_test(&built, opts.timeout, &mut failed)?;
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("boot tests failed: {}", failed.join(", ")))
    }
}

fn ci(opts: &Opts) -> Result<(), String> {
    let mut fmt = cargo();
    fmt.args(["fmt", "--all", "--check"]);
    sh(fmt)?;

    // On the host, the libraries and their tests: a package's programs
    // need libr's start-up code and panic handler, which are Plan R's
    // alone, and are checked for Plan R below. xtask and rterm are host-zone.
    let mut host = cargo();
    host.args(["clippy", "-q", "--lib", "--tests"]);
    let libs: Vec<&str> = HOST_TESTED
        .iter()
        .copied()
        .filter(|&p| p != "xtask" && p != "rterm")
        .collect();
    with_packages(&mut host, &libs);
    host.args(["--", "-D", "warnings"]);
    sh(host)?;
    let mut host_bins = cargo();
    host_bins.args([
        "clippy",
        "-q",
        "--all-targets",
        "-p",
        "xtask",
        "-p",
        "rterm",
        "--",
        "-D",
        "warnings",
    ]);
    sh(host_bins)?;
    for arch in &opts.arches {
        let user = USER_PROGRAMS.iter().map(|&(p, _)| (p, arch.kernel_target()));
        for (package, target) in [("nineboot", arch.uefi_target()), ("kernel", arch.kernel_target())]
            .into_iter()
            .chain(user)
        {
            let mut c = cargo();
            c.args([
                "clippy", "-q", "-p", package, "--target", target, "--", "-D", "warnings",
            ]);
            sh(c)?;
        }
    }

    deps::check(&root())?;
    test(&Opts {
        all_profiles: true,
        ..opts.clone()
    })?;
    oracle::run(opts)
}

//! The early console. Output goes to three places:
//!
//! - the persistent log ring (`lib/logring`), which 9boot saves to the boot
//!   volume after a warm reset;
//! - the framebuffer, as text (`lib/fbtext`);
//! - one UART, chosen from ACPI SPCR, then DBG2, then the architecture's
//!   default.
//!
//! The UART is also the console's input, when its interrupt is known
//! (from SPCR, or the default's); `devcons` reads it.

use alloc::string::String;
use core::cell::UnsafeCell;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use acpi::{AddressSpace, Gas, SpcrIrq, UartKind};
use bootinfo::{Framebuffer, LogRing, PixelFormat};
use logring::Ring;

use crate::arch;
use crate::drivers::{pl011::Pl011, uart16550::Uart16550};
use crate::port::acpi::{System, Unavailable};
use crate::port::lock::SpinLock;
use crate::port::mm::{self, MapKind};

/// A UART the console can drive.
#[derive(Debug)]
pub(crate) enum Uart {
    Ns16550(Uart16550),
    Pl011(Pl011),
}

impl Uart {
    fn putc(&mut self, b: u8) {
        match self {
            Uart::Ns16550(u) => u.putc(b),
            Uart::Pl011(u) => u.putc(b),
        }
    }

    fn getc(&mut self) -> Option<u8> {
        match self {
            Uart::Ns16550(u) => u.getc(),
            Uart::Pl011(u) => u.getc(),
        }
    }

    fn enable_rx(&mut self) {
        match self {
            Uart::Ns16550(u) => u.enable_rx(),
            Uart::Pl011(u) => u.enable_rx(),
        }
    }

    /// Builds a driver for a firmware-described UART, mapping its registers.
    fn from_acpi(kind: UartKind, base: Gas) -> Option<Uart> {
        match (base.space, kind) {
            (AddressSpace::SystemIo, k) if k.is_16550_like() => {
                Some(Uart::Ns16550(Uart16550::io(u16::try_from(base.address).ok()?)))
            }
            (AddressSpace::SystemMemory, k) if k.is_16550_like() => {
                let va = mm::map_phys(base.address, mm::PAGE, MapKind::Device)?;
                // access_size 3 (dword) means 32-bit registers, 4 bytes apart.
                let shift = if base.access_size == 3 { 2 } else { 0 };
                Some(Uart::Ns16550(Uart16550::mmio(va, shift)))
            }
            (AddressSpace::SystemMemory, k) if k.is_pl011_like() => {
                let va = mm::map_phys(base.address, mm::PAGE, MapKind::Device)?;
                Some(Uart::Pl011(Pl011::new(va)))
            }
            _ => None,
        }
    }
}

/// Where the console came from, for the boot report.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ConsoleSource {
    Spcr(UartKind),
    Dbg2(UartKind),
    Default(UartKind),
}

/// How much console output `/dev/kmesg` keeps.
const KLOG_SIZE: usize = 64 * 1024;

/// The last [`KLOG_SIZE`] bytes of console output, always kept (the persistent
/// ring needs 9boot to have set one up, and the screen is the window system's
/// once `rio` runs), and readable as `#c/kmesg`. Positions are counted from
/// boot, so a reader that falls behind skips ahead instead of seeing garbage.
struct KLog {
    buf: [u8; KLOG_SIZE],
    /// Bytes ever written.
    total: u64,
}

impl KLog {
    // Only ever built as the initialiser of the `CONSOLE` static, never on a stack.
    #[allow(clippy::large_stack_arrays)]
    const fn new() -> Self {
        Self {
            buf: [0; KLOG_SIZE],
            total: 0,
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            let i = usize::try_from(self.total % KLOG_SIZE as u64).unwrap_or(0);
            self.buf[i] = b;
            self.total += 1;
        }
    }

    /// Copies what is at position `offset` (or the oldest byte still kept)
    /// into `out`; 0 at the end.
    fn read(&self, offset: u64, out: &mut [u8]) -> usize {
        let oldest = self.total.saturating_sub(KLOG_SIZE as u64);
        let mut pos = offset.max(oldest);
        let mut n = 0;
        while n < out.len() && pos < self.total {
            out[n] = self.buf[usize::try_from(pos % KLOG_SIZE as u64).unwrap_or(0)];
            n += 1;
            pos += 1;
        }
        n
    }
}

impl fmt::Debug for KLog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KLog")
            .field("total", &self.total)
            .finish_non_exhaustive()
    }
}

/// Where output goes.
#[derive(Debug)]
struct Outputs {
    klog: KLog,
    ring: Option<Ring>,
    screen: Option<fbtext::Console<'static>>,
    uart: Option<Uart>,
}

static CONSOLE: SpinLock<Outputs> = SpinLock::new(Outputs {
    klog: KLog::new(),
    ring: None,
    screen: None,
    uart: None,
});
/// The index of the CPU printing, or [`NOBODY`].
static HOLDER: AtomicUsize = AtomicUsize::new(NOBODY);
const NOBODY: usize = usize::MAX;
/// The UART's interrupt, if known.
static IRQ: SpinLock<Option<SpcrIrq>> = SpinLock::new(None);
/// When console came from DBG2 (which carries no IRQ), its ACPI namespace and
/// MMIO base address so `acpi::init_bus` can resolve the GSI from AML `_CRS`.
static DBG2_TARGET: SpinLock<Option<(String, u64)>> = SpinLock::new(None);

pub(crate) fn init(acpi: Result<&System, &Unavailable>) -> ConsoleSource {
    let mut chosen = None;
    let mut irq = None;
    let mut dbg2_target = None;
    if let Ok(sys) = acpi {
        if let Some(s) = sys.tables.spcr()
            && let Some(u) = Uart::from_acpi(s.kind, s.base)
        {
            chosen = Some((u, ConsoleSource::Spcr(s.kind)));
            irq = s.irq;
        }
        if chosen.is_none() {
            chosen = sys.tables.dbg2().find_map(|d| {
                let kind = d.uart()?;
                let base = d.base?;
                let u = Uart::from_acpi(kind, base)?;
                dbg2_target = Some((String::from(d.namespace), base.address));
                Some((u, ConsoleSource::Dbg2(kind)))
            });
        }
    }
    let (uart, source) = chosen.unwrap_or_else(arch::default_console);
    if matches!(source, ConsoleSource::Default(_)) {
        irq = arch::DEFAULT_CONSOLE_IRQ;
    }
    CONSOLE.lock().uart = Some(uart);
    *IRQ.lock() = irq;
    *DBG2_TARGET.lock() = dbg2_target;
    source
}

/// The console UART's interrupt, if known.
pub(crate) fn input_irq() -> Option<SpcrIrq> {
    *IRQ.lock()
}

/// Sets the console UART's interrupt once resolved from AML `_CRS` (for `DBG2`).
pub(crate) fn set_input_irq(irq: SpcrIrq) {
    *IRQ.lock() = Some(irq);
}

/// Returns `(namespace, mmio_base)` if the console UART came from `DBG2`.
pub(crate) fn dbg2_target() -> Option<(String, u64)> {
    DBG2_TARGET.lock().clone()
}

/// Makes the UART interrupt when a byte arrives.
pub(crate) fn enable_input() {
    if let Some(u) = CONSOLE.lock().uart.as_mut() {
        u.enable_rx();
    }
}

/// The next byte the UART has received, if any.
pub(crate) fn getc() -> Option<u8> {
    CONSOLE.lock().uart.as_mut()?.getc()
}

/// The text grid's backing store: room for 480×270 cells, enough for a
/// 4K screen at scale 1 or an 8K one at scale 4.
struct Cells(UnsafeCell<[u8; 480 * 270]>);

// SAFETY: handed out once, by `take_cells`.
unsafe impl Sync for Cells {}

static CELLS: Cells = Cells(UnsafeCell::new([0; 480 * 270]));

/// [`CELLS`], the first time only.
fn take_cells() -> Option<&'static mut [u8]> {
    static TAKEN: AtomicBool = AtomicBool::new(false);
    // SAFETY: the flag makes this the only reference ever made.
    (!TAKEN.swap(true, Ordering::AcqRel)).then(|| unsafe { &mut *CELLS.0.get() }.as_mut_slice())
}

/// The text console on the framebuffer, for the boot report.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Screen {
    pub(crate) cols: usize,
    pub(crate) rows: usize,
    pub(crate) scale: usize,
}

/// Starts drawing console output on the firmware's framebuffer.
pub(crate) fn attach_screen(fb: Framebuffer) -> Option<Screen> {
    let width = usize::try_from(fb.width).ok()?;
    let height = usize::try_from(fb.height).ok()?;
    let stride = usize::try_from(fb.stride).ok()?;
    let bytes = (stride * height * 4) as u64;
    // A framebuffer in allocatable RAM would be handed out as free pages
    // (and is cacheable through the direct map).
    if bytes > fb.size || mm::overlaps_usable(fb.phys, bytes) {
        return None;
    }
    let va = mm::map_phys(fb.phys, bytes, MapKind::WriteCombining)?;
    crate::port::display::register_gop(fb, va);
    let surface = fbtext::Surface {
        base: va as *mut u32,
        width,
        height,
        stride,
        format: match fb.format {
            PixelFormat::Rgbx => fbtext::Format::Rgbx,
            PixelFormat::Bgrx => fbtext::Format::Bgrx,
        },
    };
    // SAFETY: the mapping covers `stride * height` pixels, and nothing else
    // in the kernel touches the framebuffer.
    let screen = unsafe { fbtext::Console::new(surface, take_cells()?) }?;
    let info = Screen {
        cols: screen.cols(),
        rows: screen.rows(),
        scale: screen.scale(),
    };
    CONSOLE.lock().screen = Some(screen);
    Some(info)
}

/// Starts copying console output into the log ring 9boot set up, and
/// returns the ring's boot number.
pub(crate) fn attach_ring(r: LogRing) -> Option<u64> {
    let va = mm::map_phys(r.phys, r.size, MapKind::WriteCombining)?;
    // SAFETY: the mapping covers the ring, which is outside the direct map
    // and used by nothing else.
    let ring = unsafe { Ring::new(va as *mut u8, usize::try_from(r.size).ok()?) }?;
    let boot = ring.found()?.boot;
    CONSOLE.lock().ring = Some(ring);
    Some(boot)
}

struct Writer<'a>(&'a mut Outputs);

impl Writer<'_> {
    fn write_bytes(&mut self, bytes: &[u8]) {
        let o = &mut *self.0;
        o.klog.write(bytes);
        if let Some(r) = o.ring.as_mut() {
            r.write(bytes);
        }
        if !SCREEN_SUSPENDED.load(Ordering::Acquire)
            && let Some(screen) = o.screen.as_mut()
        {
            screen.write(bytes);
        }
        if let Some(u) = o.uart.as_mut() {
            for &b in bytes {
                if b == b'\n' {
                    u.putc(b'\r');
                }
                u.putc(b);
            }
        }
    }
}

impl Write for Writer<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.write_bytes(s.as_bytes());
        Ok(())
    }
}

static PANICKING: AtomicBool = AtomicBool::new(false);
static SCREEN_SUSPENDED: AtomicBool = AtomicBool::new(false);

/// Suspends text-mode `fbtext` output while `#i` owns the screen.
pub(crate) fn suspend_screen() {
    SCREEN_SUSPENDED.store(true, Ordering::Release);
}

/// Resumes text-mode `fbtext` output once the last `#i` client closes.
pub(crate) fn resume_screen() {
    SCREEN_SUSPENDED.store(false, Ordering::Release);
}

/// Enters panic mode: from now on, output takes the console even if the
/// code that panicked holds it. Returns false if already panicking, so a
/// nested panic can give up instead of recursing.
pub(crate) fn begin_panic() -> bool {
    SCREEN_SUSPENDED.store(false, Ordering::Release);
    !PANICKING.swap(true, Ordering::AcqRel)
}

/// How many times a panicking CPU tries for a console another CPU holds
/// before taking it over.
const PANIC_PATIENCE: u32 = 10_000_000;

pub(crate) fn print(args: fmt::Arguments<'_>) {
    with_outputs(|o| {
        let _ = Writer(o).write_fmt(args);
    });
}

/// Reads the kept console output from position `offset` (`#c/kmesg`).
pub(crate) fn klog_read(offset: u64, out: &mut [u8]) -> usize {
    CONSOLE.lock().klog.read(offset, out)
}

/// Adds `bytes` to the kept console output and the UART, not to the screen
/// (`rio` owns it) or the log ring (`#c/kmesg` written by a program, such as
/// `usb/usbd`). The UART is how a board with a serial cable is followed.
pub(crate) fn klog_append(bytes: &[u8]) {
    with_outputs(|o| {
        o.klog.write(bytes);
        if let Some(u) = o.uart.as_mut() {
            for &b in bytes {
                if b == b'\n' {
                    u.putc(b'\r');
                }
                u.putc(b);
            }
        }
    });
}

/// Writes `bytes` as they are, which need not be whole UTF-8.
pub(crate) fn write_bytes(bytes: &[u8]) {
    with_outputs(|o| Writer(o).write_bytes(bytes));
}

/// Runs `f` with the console held, as `print` must have it.
fn with_outputs(f: impl FnOnce(&mut Outputs)) {
    let me = arch::cpu_index();
    let panicking = PANICKING.load(Ordering::Acquire);
    let guard = if HOLDER.load(Ordering::Relaxed) == me {
        // Re-entered on this CPU: a trap or panic while printing. Outside
        // panic mode the output is dropped; in it the console is taken over.
        if !panicking {
            return;
        }
        // SAFETY: the panic path never returns to the interrupted printer.
        unsafe { CONSOLE.force_unlock() };
        CONSOLE.try_lock()
    } else if panicking {
        // Another CPU may have stopped while holding it.
        (0..PANIC_PATIENCE).find_map(|_| CONSOLE.try_lock()).or_else(|| {
            // SAFETY: as above; a CPU stuck that long is not coming back.
            unsafe { CONSOLE.force_unlock() };
            CONSOLE.try_lock()
        })
    } else {
        Some(CONSOLE.lock())
    };
    if let Some(mut c) = guard {
        HOLDER.store(me, Ordering::Relaxed);
        f(&mut c);
        HOLDER.store(NOBODY, Ordering::Relaxed);
    }
}

/// Tests run by [`crate::port::ktest`].
pub(crate) mod ktests {
    use super::CONSOLE;
    use crate::port::ktest::{Fail, TestResult};
    use crate::println;

    /// A line printed now is drawn on the screen.
    pub(crate) fn screen_shows_text() -> TestResult {
        if CONSOLE.lock().screen.is_none() {
            return Err(Fail::Skipped("no framebuffer"));
        }
        println!("ktest: drawing on the screen");
        let outputs = CONSOLE.lock();
        let screen = outputs.screen.as_ref().ok_or("screen gone")?;
        // The cursor is at the start of the line after the one printed.
        let (_, row) = screen.cursor();
        let row = row.checked_sub(1).ok_or("cursor did not move")?;
        if !screen.text(row).starts_with(b"ktest: drawing on the screen") {
            return Err("line not in the text grid".into());
        }
        // Read back the first inked pixel of the line's first glyph, `k`.
        let (left, top) = screen.cell_origin(0, row);
        let glyph = fbtext::glyph(b'k');
        let gy = glyph.iter().position(|&r| r != 0).ok_or("blank glyph")?;
        let gx = glyph[gy].leading_zeros() as usize;
        let scale = screen.scale();
        if screen.pixel(left + gx * scale, top + gy * scale) == Some(screen.ink()) {
            Ok(())
        } else {
            Err("glyph not on the screen".into())
        }
    }

    /// A line printed now is in the log ring.
    pub(crate) fn ring_records_output() -> TestResult {
        const LINE: &[u8] = b"ktest: checking the log ring\n";
        if CONSOLE.lock().ring.is_none() {
            return Err(Fail::Skipped("no log ring"));
        }
        println!("ktest: checking the log ring");
        let outputs = CONSOLE.lock();
        let (older, newer) = outputs.ring.as_ref().ok_or("ring gone")?.contents();
        if joined_ends_with(older, newer, LINE) {
            Ok(())
        } else {
            Err("line not at the end of the ring".into())
        }
    }

    /// A line printed now can be read back through `#c/kmesg`'s buffer, and a
    /// reader far behind skips to the oldest byte kept.
    pub(crate) fn klog_records_output() -> TestResult {
        println!("ktest: checking kmesg");
        // Other CPUs may print too, so look in what came last, not at its end.
        let total = CONSOLE.lock().klog.total;
        let mut got = [0u8; 1024];
        let n = super::klog_read(total.saturating_sub(1024), &mut got);
        if !got[..n].windows(21).any(|w| w == b"ktest: checking kmesg") {
            return Err("line not in the kmesg buffer".into());
        }
        // A position before the oldest kept byte starts at the oldest.
        let n = super::klog_read(0, &mut got);
        if n == 0 {
            return Err("nothing readable from position 0".into());
        }
        // Past the end reads nothing.
        if super::klog_read(u64::MAX, &mut got) != 0 {
            return Err("read past the end gave bytes".into());
        }
        super::klog_append(b"");
        Ok(())
    }

    /// True if `a` followed by `b` ends with `want`.
    fn joined_ends_with(a: &[u8], b: &[u8], want: &[u8]) -> bool {
        match want.len().checked_sub(b.len()) {
            None | Some(0) => b.ends_with(want),
            Some(n) => want.ends_with(b) && a.ends_with(&want[..n]),
        }
    }
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => { $crate::port::console::print(format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! println {
    () => { $crate::print!("\n") };
    ($($arg:tt)*) => { $crate::port::console::print(format_args!("{}\n", format_args!($($arg)*))) };
}

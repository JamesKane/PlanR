//! amd64 support.

mod apic;
pub(crate) mod context;
mod cpu;
mod ioapic;
pub(crate) mod mmu;
pub(crate) mod protect;
mod smp;
mod trap;

pub(crate) use smp::{hwid, send_ipi, start_cpus};
pub(crate) use trap::{CpuLocal, breakpoint, copy_in, copy_out, frame_pointer, probe_read, probe_user_read, snapshot};

use core::arch::{asm, global_asm};

use acpi::{AddressSpace, Polarity, SpcrIrq, Trigger, UartKind};

use super::ExitCode;
use crate::drivers::hpet::Hpet;
use crate::drivers::uart16550::Uart16550;
use crate::port::acpi::System;
use crate::port::config::Config;
use crate::port::console::{ConsoleSource, Uart};
use crate::port::cpu::Cpu;
use crate::port::intr;
use crate::port::ktest::TestFn;
use crate::port::lock::SpinLock;
use crate::port::mm::{self, MapKind};
use crate::println;

/// IDT vectors: 0-31 exceptions, 32-47 the (masked) 8259s, then GSIs from
/// the I/O APICs, then the local APIC's own interrupts.
pub(crate) const NVEC: usize = 256;
const PIC_VECTOR_BASE: u8 = 0x20;
pub(crate) const GSI_VECTOR_BASE: u8 = 0x30;
pub(crate) const TIMER_VECTOR: u8 = 0xf0;
/// Used by the in-kernel tests' self-IPI.
pub(crate) const TEST_VECTOR: usize = 0xf1;
/// Wakes a CPU to look for work ([`crate::port::cpu::call`]).
pub(crate) const WAKE_VECTOR: usize = 0xf2;
/// Asks a CPU to flush its TLB ([`crate::port::mmu::shootdown`]).
pub(crate) const SHOOTDOWN_VECTOR: usize = 0xf3;
pub(crate) const ERROR_VECTOR: u8 = 0xfe;
pub(crate) const SPURIOUS_VECTOR: u8 = 0xff;

static HPET: SpinLock<Option<Hpet>> = SpinLock::new(None);

/// Installs the trap vectors. First thing the kernel does, so even an
/// early fault powers off with a failure instead of resetting.
pub(crate) fn init_traps() {
    trap::init();
}

pub(crate) const NAME: &str = "amd64";

// Entry from 9boot: rdi = &BootInfo, rsp = top of the boot stack, boot page
// tables live, interrupts off (ADR 0010).
global_asm!(
    ".section .text.boot, \"ax\"",
    ".global _start",
    "_start:",
    "    and rsp, -16",
    "    xor ebp, ebp",
    "    call {kmain}",
    "2:  cli",
    "    hlt",
    "    jmp 2b",
    kmain = sym crate::kmain,
);

/// Abandons the current stack for the one ending at `top` and calls
/// `f(arg)` there, as the first frame of the backtrace.
pub(crate) fn run_on_stack(top: u64, f: extern "C" fn(usize) -> !, arg: usize) -> ! {
    // SAFETY: `top` is the 16-byte-aligned top of a mapped stack nothing
    // else uses, and `f` never returns, so nothing on the old stack is
    // needed again.
    unsafe {
        asm!(
            "mov rsp, {top}",
            "xor ebp, ebp",
            "call {f}",
            "ud2",
            top = in(reg) top,
            f = in(reg) f,
            in("rdi") arg,
            options(noreturn),
        );
    }
}

pub(crate) fn init(_acpi: Option<&System>) {}

/// Takes over interrupt delivery from the firmware: masks the 8259s,
/// enables the local APIC, masks every I/O APIC input, and starts the
/// timer. Returns the clock counter's (the TSC's) frequency.
pub(crate) fn init_interrupts(acpi: Option<&System>, config: &Config<'_>) -> Result<u64, &'static str> {
    let madt = acpi
        .and_then(|s| s.tables.madt())
        .ok_or("no MADT (ACPI is required, ADR 0003)")?;
    if madt.has_8259() {
        disable_8259();
    }
    apic::init(&madt, !config.is("apic", "xapic"), !config.is("apictimer", "oneshot"))?;
    ioapic::init(&madt)?;
    let hpet = acpi.and_then(|s| s.tables.hpet()).and_then(|t| {
        let va = mm::map_phys(t.base.address, mm::PAGE, MapKind::Device)?;
        let h = Hpet::new(va)?;
        // Started here, not only by TSC calibration: the TSC may come from
        // CPUID or the PIT, and the HPET's other users need it counting.
        h.enable();
        println!(
            "hpet: at {:#x}, {} MHz, {} comparators",
            t.base.address,
            h.frequency() / 1_000_000,
            h.comparators()
        );
        Some(h)
    });
    *HPET.lock() = hpet;
    let force = match config.get("tsc") {
        Some("hpet") => Some(apic::TscSource::Hpet),
        Some("pit") => Some(apic::TscSource::Pit),
        _ => None,
    };
    apic::init_timer(hpet, force)
}

/// Remaps the 8259s clear of the exception vectors and masks every input.
/// A spurious IRQ 7 or 15 can still arrive at `PIC_VECTOR_BASE + 7 or 15`.
fn disable_8259() {
    const ICW1_INIT: u8 = 0x11;
    for (cmd, data, base, wiring) in [(0x20, 0x21, PIC_VECTOR_BASE, 4), (0xa0, 0xa1, PIC_VECTOR_BASE + 8, 2)] {
        outb(cmd, ICW1_INIT);
        outb(data, base);
        outb(data, wiring); // master: slave on IRQ 2; slave: cascade identity 2
        outb(data, 0x01); // 8086 mode
        outb(data, 0xff); // mask everything
    }
}

/// Called by the trap handler for vectors 32-255.
pub(super) fn interrupt(vector: u8) -> bool {
    match vector {
        SPURIOUS_VECTOR => true, // no EOI for a spurious interrupt
        v if (PIC_VECTOR_BASE..GSI_VECTOR_BASE).contains(&v) => {
            // A spurious 8259 interrupt: the inputs are all masked.
            true
        }
        v => {
            let handled = intr::dispatch(usize::from(v));
            apic::eoi();
            handled
        }
    }
}

/// Installs the handlers for the kernel's own inter-processor interrupts.
pub(crate) fn register_ipis() -> Result<(), &'static str> {
    intr::register(WAKE_VECTOR, "wake", crate::port::cpu::wake).map_err(|_| "wake vector busy")?;
    intr::register(SHOOTDOWN_VECTOR, "shootdown", crate::port::mmu::answer_shootdown)
        .map_err(|_| "shootdown vector busy")
}

const IA32_GS_BASE: u32 = 0xc000_0101;

/// Points the calling CPU's `GS` base at its [`Cpu`].
pub(crate) fn set_cpu_local(cpu: &'static Cpu) {
    // SAFETY: the kernel does not otherwise use GS; `cpu_index` reads
    // through it.
    unsafe { cpu::wrmsr(IA32_GS_BASE, (&raw const *cpu) as u64) };
}

/// The calling CPU's index, the first field of its [`Cpu`].
pub(crate) fn cpu_index() -> usize {
    let i: usize;
    // SAFETY: `set_cpu_local` pointed GS at this CPU's `Cpu`.
    unsafe { asm!("mov {}, gs:[0]", out(reg) i, options(nostack, readonly, preserves_flags)) };
    i
}

pub(crate) fn self_ipi(vector: usize) {
    if let Ok(v) = u8::try_from(vector) {
        apic::self_ipi(v);
    }
}

/// The clock counter: the TSC.
pub(crate) fn counter() -> u64 {
    cpu::rdtsc()
}

/// Arms the timer for when [`counter`] reaches `deadline`.
pub(crate) fn timer_at(deadline: u64) {
    apic::timer_at(deadline);
}

/// A saved interrupt state (`RFLAGS`), from [`splhi`].
#[derive(Debug, Clone, Copy)]
#[must_use]
pub(crate) struct Pl(u64);

const RFLAGS_IF: u64 = 1 << 9;

/// Disables interrupts and returns the previous state for [`splx`].
pub(crate) fn splhi() -> Pl {
    let flags: u64;
    // SAFETY: saves RFLAGS and clears IF; the stack use is balanced.
    unsafe { asm!("pushfq", "pop {}", "cli", out(reg) flags, options(nomem, preserves_flags)) };
    Pl(flags)
}

/// Restores the interrupt state saved by [`splhi`].
pub(crate) fn splx(pl: Pl) {
    if pl.0 & RFLAGS_IF != 0 {
        // SAFETY: re-enables interrupts that were on before `splhi`.
        unsafe { asm!("sti", options(nomem, nostack)) };
    }
}

/// True if interrupts are on.
pub(crate) fn interrupts_enabled() -> bool {
    let flags: u64;
    // SAFETY: reads RFLAGS; the stack use is balanced.
    unsafe { asm!("pushfq", "pop {}", out(reg) flags, options(nomem, preserves_flags)) };
    flags & RFLAGS_IF != 0
}

/// Enables interrupts.
pub(crate) fn spllo() {
    // SAFETY: the trap vectors and the local APIC are set up.
    unsafe { asm!("sti", options(nomem, nostack)) };
}

/// Waits for an interrupt with interrupts enabled, and returns with them
/// still enabled. `sti` holds off interrupts for one instruction, so one
/// arriving just before the `hlt` still wakes it. Not for use with a lock
/// held.
pub(crate) fn idle() {
    // SAFETY: as for `spllo`.
    unsafe { asm!("sti", "hlt", options(nomem, nostack)) };
}

/// amd64 in-kernel tests, run after the portable ones.
pub(crate) const KTESTS: &[(&str, TestFn)] = &[
    ("cpu: SMEP on every CPU", protect::ktests::smep),
    ("cpu: SMAP on every CPU", protect::ktests::smap),
    ("cpu: UMIP on every CPU", protect::ktests::umip),
    ("ioapic: HPET interrupt delivered", hpet_through_ioapic),
    ("clock: TSC frequency agrees with the HPET", tsc_matches_hpet),
];

/// The TSC frequency the clock runs on is within 1% of a fresh measurement
/// against the HPET. With `tsc=pit` this checks the PIT calibration.
fn tsc_matches_hpet() -> crate::port::ktest::TestResult {
    use crate::port::ktest::Fail;

    let h = (*HPET.lock()).ok_or(Fail::Skipped("no HPET"))?;
    let (used, measured) = (apic::tsc_hz(), apic::calibrate_tsc(h));
    println!(
        "ktest: TSC {} kHz in use, {} kHz against the HPET",
        used / 1000,
        measured / 1000
    );
    if used.abs_diff(measured) * 100 <= measured {
        Ok(())
    } else {
        Err("more than 1% apart".into())
    }
}

/// An HPET comparator raises an edge on an I/O APIC input, which must
/// arrive at the GSI's vector: the external interrupt path end to end.
fn hpet_through_ioapic() -> crate::port::ktest::TestResult {
    use crate::port::ktest::Fail;
    use core::sync::atomic::{AtomicU64, Ordering};

    static HITS: AtomicU64 = AtomicU64::new(0);
    fn hit() {
        HITS.fetch_add(1, Ordering::Relaxed);
    }

    let h = (*HPET.lock()).ok_or(Fail::Skipped("no HPET"))?;
    // Prefer inputs above the ISA range: nothing else is wired there.
    let (n, gsi) = (0..h.comparators())
        .flat_map(|n| {
            let cap = h.route_capability(n);
            (0..32).rev().filter(move |b| cap & (1 << b) != 0).map(move |b| (n, b))
        })
        .find(|&(_, gsi)| gsi >= 16 && ioapic::exists(gsi) && ioapic::vector(gsi).is_some())
        .ok_or(Fail::Skipped("no comparator routable above the ISA range"))?;
    let vector = usize::from(ioapic::vector(gsi).ok_or("no vector")?);
    intr::register(vector, "ktest hpet", hit).map_err(|_| "GSI vector busy")?;
    ioapic::route(gsi, acpi::Polarity::High, acpi::Trigger::Edge, apic::id())?;
    let before = HITS.load(Ordering::Relaxed);
    h.arm(n, gsi, h.counter().wrapping_add(h.ticks(1_000_000)));
    let ok = crate::port::clock::wait_until(|| HITS.load(Ordering::Relaxed) > before, 1_000_000_000);
    h.disarm(n);
    ioapic::mask(gsi);
    if ok {
        println!("ktest: HPET comparator {n} via GSI {gsi}, vector {vector:#x}");
        Ok(())
    } else {
        Err("no interrupt within 1 s".into())
    }
}

/// No exception levels on amd64.
pub(crate) fn current_el() -> u8 {
    0
}

/// COM1, the conventional PC serial port. Harmless if absent.
pub(crate) fn default_console() -> (Uart, ConsoleSource) {
    (
        Uart::Ns16550(Uart16550::io(0x3f8)),
        ConsoleSource::Default(UartKind::Ns16550),
    )
}

/// COM1's interrupt, ISA IRQ 4, for the default console.
pub(crate) const DEFAULT_CONSOLE_IRQ: Option<SpcrIrq> = Some(SpcrIrq::Pic(4));

/// Installs `handler` for a device interrupt and routes it, unmasked, to
/// this CPU; returns its vector. A GSI below 16 is an ISA line (high,
/// edge); any other is shared (low, level), as PCI's are.
pub(crate) fn enable_irq(irq: SpcrIrq, name: &'static str, handler: intr::Handler) -> Result<usize, &'static str> {
    let (gsi, polarity, trigger) = match irq {
        SpcrIrq::Pic(n) => ioapic::isa(n).ok_or("no such ISA IRQ")?,
        SpcrIrq::Gsi(g) if g < 16 => (g, Polarity::High, Trigger::Edge),
        SpcrIrq::Gsi(g) => (g, Polarity::Low, Trigger::Level),
    };
    if !ioapic::exists(gsi) {
        return Err("no I/O APIC has that GSI");
    }
    let vector = usize::from(ioapic::vector(gsi).ok_or("GSI beyond the vector range")?);
    intr::register(vector, name, handler).map_err(|_| "vector already in use")?;
    ioapic::route(gsi, polarity, trigger, apic::id())?;
    Ok(vector)
}

pub(crate) fn halt() -> ! {
    loop {
        // SAFETY: stops this CPU until an interrupt; interrupts are off.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) };
    }
}

/// Powers the machine off via ACPI `\_S5` (`PM1a_CNT` / `PM1b_CNT`), falling
/// back to QEMU's `isa-debug-exit` and then `hlt`.
pub(crate) fn poweroff() -> ! {
    if crate::port::config::halt_on_exit() {
        crate::println!("kernel: halted (exit=halt); reset or power-cycle to continue");
        halt();
    }
    if let Some(s5) = crate::port::acpi::s5_info() {
        const SLP_EN: u16 = 1 << 13;
        crate::println!("acpi: S5 power-off (typa={} typb={})", s5.slp_typa, s5.slp_typb);
        let write_pm1 = |reg: Option<acpi::Gas>, typ: u8| {
            let Some(reg) = reg else { return };
            let val = (u16::from(typ) << 10) | SLP_EN;
            match reg.space {
                AddressSpace::SystemIo => {
                    if let Ok(port) = u16::try_from(reg.address) {
                        outw(port, val);
                    }
                }
                AddressSpace::SystemMemory => {
                    if let Some(va) = mm::map_phys(reg.address, 2, MapKind::Device) {
                        // SAFETY: FADT PM1 control register mapped as device MMIO.
                        unsafe { (va as *mut u16).write_volatile(val) };
                    }
                }
                _ => {}
            }
        };
        write_pm1(s5.pm1a, s5.slp_typa);
        write_pm1(s5.pm1b, s5.slp_typb);
        crate::port::clock::spin_until(|| false, 100_000_000);
    }
    exit(ExitCode::Success)
}

/// QEMU's `isa-debug-exit` device (port 0xf4) makes QEMU exit with status
/// `(value << 1) | 1`: 99 for success, 97 for failure. On real hardware the
/// write goes nowhere and we halt.
pub(crate) fn exit(code: ExitCode) -> ! {
    if crate::port::config::halt_on_exit() {
        crate::println!("kernel: halted (exit=halt); reset or power-cycle to continue");
        halt();
    }
    let v: u32 = match code {
        ExitCode::Success => 0x31,
        ExitCode::Failure => 0x30,
    };
    // SAFETY: a write to an unused I/O port has no effect.
    unsafe { asm!("out dx, eax", in("dx") 0xf4u16, in("eax") v, options(nomem, nostack)) };
    halt()
}

/// Resets the machine warm, keeping RAM and so the log ring: through the
/// FADT reset register, else the PCI reset control port, else the
/// keyboard controller.
/// How [`reset`] will first try to reset the machine.
pub(crate) fn reset_method(acpi: Option<&System>) -> &'static str {
    let fadt_reset = acpi
        .and_then(|s| s.tables.fadt())
        .and_then(|f| f.reset())
        .or_else(crate::port::acpi::reset_info);
    match fadt_reset {
        Some((reg, _)) if reg.space == AddressSpace::SystemIo => "the FADT reset register (I/O port)",
        Some((reg, _)) if reg.space == AddressSpace::SystemMemory => "the FADT reset register (memory)",
        _ => "the PCI reset control port",
    }
}

pub(crate) fn reset(acpi: Option<&System>) -> ! {
    // SAFETY: a barrier; drains the write-combining buffers (the log ring).
    unsafe { asm!("sfence", options(nostack, preserves_flags)) };
    let fadt_reset = acpi
        .and_then(|s| s.tables.fadt())
        .and_then(|f| f.reset())
        .or_else(crate::port::acpi::reset_info);
    match fadt_reset {
        Some((reg, value)) if reg.space == AddressSpace::SystemIo => {
            if let Ok(port) = u16::try_from(reg.address) {
                outb(port, value);
            }
        }
        Some((reg, value)) if reg.space == AddressSpace::SystemMemory => {
            if let Some(va) = mm::map_phys(reg.address, 1, MapKind::Device) {
                // SAFETY: the firmware's reset register, just mapped.
                unsafe { (va as *mut u8).write_volatile(value) };
            }
        }
        _ => {}
    }
    crate::port::clock::spin_until(|| false, 100_000_000);
    outb(0xcf9, 0x02); // reset control: arm a hard reset...
    outb(0xcf9, 0x06); // ...and start it
    crate::port::clock::spin_until(|| false, 100_000_000);
    outb(0x64, 0xfe); // keyboard controller: pulse the reset line
    halt()
}

pub(crate) fn inb(port: u16) -> u8 {
    let v: u8;
    // SAFETY: port I/O to a device the caller owns.
    unsafe { asm!("in al, dx", out("al") v, in("dx") port, options(nomem, nostack)) };
    v
}

pub(crate) fn outb(port: u16, v: u8) {
    // SAFETY: port I/O to a device the caller owns.
    unsafe { asm!("out dx, al", in("dx") port, in("al") v, options(nomem, nostack)) };
}

pub(crate) fn inw(port: u16) -> u16 {
    let v: u16;
    // SAFETY: port I/O to a device the caller owns.
    unsafe { asm!("in ax, dx", out("ax") v, in("dx") port, options(nomem, nostack)) };
    v
}

pub(crate) fn inl(port: u16) -> u32 {
    let v: u32;
    // SAFETY: port I/O to a device the caller owns.
    unsafe { asm!("in eax, dx", out("eax") v, in("dx") port, options(nomem, nostack)) };
    v
}

pub(crate) fn outl(port: u16, v: u32) {
    // SAFETY: port I/O to a device the caller owns.
    unsafe { asm!("out dx, eax", in("dx") port, in("eax") v, options(nomem, nostack)) };
}

pub(crate) fn outw(port: u16, v: u16) {
    // SAFETY: port I/O to a device the caller owns.
    unsafe { asm!("out dx, ax", in("dx") port, in("ax") v, options(nomem, nostack)) };
}

/// Allocates a free IDT vector for PCI MSI/MSI-X targeting the boot CPU's
/// local APIC.
pub(crate) fn alloc_msi(_dev_id: u32, _event_id: u32) -> crate::port::error::Result<crate::port::irq::MsiTarget> {
    for vec in 0x50usize..usize::from(TIMER_VECTOR) {
        if intr::is_free(vec) {
            let dest = apic::id() & 0xff;
            #[allow(clippy::cast_possible_truncation)]
            return Ok(crate::port::irq::MsiTarget {
                addr: 0xfee0_0000 | (u64::from(dest) << 12),
                data: vec as u32,
                vector: vec,
            });
        }
    }
    Err("no free MSI vectors".into())
}

/// An IDT vector needs no release beyond unregistering its handler.
pub(crate) fn free_msi(_dev_id: u32, _event_id: u32, _vector: usize) {}

/// Routes GSI `gsi` through the I/O APIC to the boot CPU and returns its IDT
/// vector.
pub(crate) fn enable_gsi(gsi: u32, level: bool, active_low: bool) -> crate::port::error::Result<usize> {
    let pol = if active_low { Polarity::Low } else { Polarity::High };
    let trig = if level { Trigger::Level } else { Trigger::Edge };
    let vec = ioapic::route(gsi, pol, trig, apic::id())?;
    Ok(usize::from(vec))
}

/// Masks GSI `gsi` in the I/O APIC.
pub(crate) fn disable_gsi(gsi: u32) {
    ioapic::mask(gsi);
}

/// x86-64 DMA is cache-coherent; issue a store/memory fence.
pub(crate) fn dma_clean_range(_virt: u64, _len: usize) {
    // SAFETY: memory fence only.
    unsafe { asm!("sfence", options(nostack, preserves_flags)) };
}

/// x86-64 DMA is cache-coherent; issue a load/memory fence.
pub(crate) fn dma_invalidate_range(_virt: u64, _len: usize) {
    // SAFETY: memory fence only.
    unsafe { asm!("lfence", options(nostack, preserves_flags)) };
}

/// Reads 64 bits of hardware entropy via `RDRAND` if CPUID reports support.
pub(crate) fn hw_random_u64() -> Option<u64> {
    let ecx: u32;
    // SAFETY: CPUID leaf 1 is universally available on x86-64.
    unsafe {
        asm!(
            "push rbx",
            "mov eax, 1",
            "cpuid",
            "pop rbx",
            out("ecx") ecx,
            out("eax") _,
            out("edx") _,
            options(nomem),
        );
    }
    if ecx & (1 << 30) == 0 {
        return None;
    }
    for _ in 0..10 {
        let mut val: u64;
        let mut ok: u8;
        // SAFETY: CPUID confirmed RDRAND support above.
        unsafe {
            asm!(
                "rdrand {val}",
                "setc {ok}",
                val = out(reg) val,
                ok = out(reg_byte) ok,
                options(nomem, nostack),
            );
        }
        if ok != 0 {
            return Some(val);
        }
    }
    None
}

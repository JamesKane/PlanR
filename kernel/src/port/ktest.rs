//! In-kernel tests, run at boot when `plan9.ini` says `test=1`.
//!
//! These cover what host unit tests cannot: code that needs the real CPU,
//! its exception machinery and page tables. Each test prints one line;
//! `cargo xtask test` reads the console.

use crate::arch;
use crate::drivers::{ahci, nvme, virtio_blk, virtio_gpu, virtio_input, virtio_net, virtio_rng, xhci};
use crate::port::{
    acpi, chan, clock, console, cpu, devdraw, devip, devmgr, display, dma, exec, heap, intr, mm, mmu, pci, proc, qlock,
    syscall, trap, uaccess,
};
use crate::println;
use alloc::vec::Vec;

/// Why a test did not pass.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Fail {
    Failed(&'static str),
    /// The machine lacks what the test needs; not a failure.
    Skipped(&'static str),
}

impl From<&'static str> for Fail {
    fn from(why: &'static str) -> Fail {
        Fail::Failed(why)
    }
}

pub(crate) type TestResult = Result<(), Fail>;
pub(crate) type TestFn = fn() -> TestResult;

const TESTS: &[(&str, TestFn)] = &[
    ("trap: breakpoint resumes", trap::ktests::breakpoint_resumes),
    (
        "trap: backtrace symbols name functions",
        trap::ktests::symbols_name_functions,
    ),
    ("trap: probe reads mapped memory", trap::ktests::probe_reads_mapped),
    (
        "trap: fixup recovers unmapped read",
        trap::ktests::probe_recovers_unmapped,
    ),
    (
        "trap: fixup recovers bad address",
        trap::ktests::probe_recovers_bad_address,
    ),
    (
        "trap: user page guarded from the kernel",
        trap::ktests::user_page_guarded,
    ),
    ("mm: frames free and align", mm::ktests::frames_free_and_align),
    ("mm: kernel stack has a guard page", mm::ktests::stack_has_guard),
    ("mm: freed stacks are reused", mm::ktests::stacks_free),
    ("mmu: kernel text translates", mmu::ktests::image_translates),
    (
        "proc: own context cannot sleep",
        proc::ktests::own_context_not_sleepable,
    ),
    ("proc: threads take turns", proc::ktests::threads_take_turns),
    ("proc: higher priority runs first", proc::ktests::priority_first),
    ("proc: the clock preempts", proc::ktests::clock_preempts),
    ("proc: state survives a switch", proc::ktests::state_survives_switch),
    ("proc: dead threads are freed", proc::ktests::dead_threads_freed),
    ("proc: sleep and wakeup", proc::ktests::sleep_and_wakeup),
    ("proc: rendezvous swaps values", proc::ktests::rendezvous_swaps),
    ("proc: a timed sleep ends on time", proc::ktests::timed_sleep_ends),
    ("qlock: excludes", qlock::ktests::qlock_excludes),
    ("qlock: rwlock excludes", qlock::ktests::rwlock_excludes),
    ("mmu: address spaces are separate", mmu::ktests::spaces_are_separate),
    ("uaccess: copies are checked", uaccess::ktests::copies_checked),
    (
        "syscall: user threads make system calls",
        syscall::ktests::user_threads_call,
    ),
    (
        "syscall: a user fault ends the thread",
        syscall::ktests::user_fault_kills,
    ),
    ("chan: names clean as cleanname cleans them", chan::ktests::names_clean),
    ("chan: errors name the file", chan::ktests::errors_name_files),
    (
        "devmgr: lifecycle, gate revocation, and reattach",
        devmgr::ktests::lifecycle_and_gate,
    ),
    (
        "dma: alloc, sync, and frame recovery",
        dma::ktests::dma_alloc_sync_and_free,
    ),
    (
        "acpi: AML bus enumerates platform devices",
        acpi::ktests::aml_bus_enumerated,
    ),
    (
        "pci: ECAM discovers QEMU devices",
        pci::ktests::pci_ecam_discovers_devices,
    ),
    (
        "sd: virtio-blk reads GPT and survives reset",
        virtio_blk::ktests::virtio_blk_reads_gpt_and_resets,
    ),
    (
        "sd: nvme read, write, flush, and reset",
        nvme::ktests::nvme_rw_flush_and_reset,
    ),
    (
        "sd: ahci read, write, flush, and reset",
        ahci::ktests::ahci_rw_flush_and_reset,
    ),
    (
        "usb: xhci enumerates HID keyboard",
        xhci::ktests::xhci_enumerates_usb_kbd,
    ),
    (
        "rng: virtio-rng seeds CSPRNG and survives reset",
        virtio_rng::ktests::virtio_rng_seeds_and_resets,
    ),
    (
        "net: virtio-net exchanges ARP and survives reset",
        virtio_net::ktests::virtio_net_arp_and_reset,
    ),
    (
        "ip: loopback TCPv4/TCPv6 and UDPv4/UDPv6 end-to-end",
        devip::ktests::loopback_tcp_and_udp_dual_stack,
    ),
    (
        "display: active backend renders scanout",
        display::ktests::display_backend_active,
    ),
    (
        "draw: software cursor composites and clips",
        devdraw::ktests::sw_cursor_composite,
    ),
    (
        "gpu: virtio-gpu scanout and reset rebind",
        virtio_gpu::ktests::virtio_gpu_scanout_and_rebind,
    ),
    (
        "input: virtio-input enumerated and survives reset",
        virtio_input::ktests::virtio_input_enumerated_and_rebind,
    ),
    ("exec: programs' memory is freed", exec::ktests::memory_freed),
    ("heap: collections allocate", heap::ktests::collections_work),
    ("heap: empty slabs return", heap::ktests::slabs_return),
    ("heap: large aligned block", heap::ktests::large_aligned),
    ("console: text drawn on the screen", console::ktests::screen_shows_text),
    (
        "console: output kept in the log ring",
        console::ktests::ring_records_output,
    ),
    (
        "console: output kept for /dev/kmesg",
        console::ktests::klog_records_output,
    ),
    ("clock: counter advances", clock::ktests::counter_advances),
    ("intr: self-IPI delivered", intr::ktests::self_ipi_delivered),
    ("clock: ticks arrive at HZ", clock::ktests::ticks_arrive),
    ("smp: every listed CPU online", cpu::ktests::all_online),
    ("smp: every CPU's clock ticks", cpu::ktests::each_cpu_ticks),
    ("smp: a call runs on its target", cpu::ktests::call_runs_on_target),
    ("smp: spin lock serializes CPUs", cpu::ktests::lock_serializes),
    (
        "smp: TLB shootdown reaches every CPU",
        mmu::ktests::shootdown_reaches_all,
    ),
];

/// Runs every test, portable then architecture-specific, and returns the
/// number that failed.
pub(crate) fn run() -> usize {
    let (mut passed, mut failed, mut skipped) = (0, 0, 0);
    let mut failures: Vec<alloc::string::String> = Vec::new();
    for (name, test) in TESTS.iter().chain(arch::KTESTS) {
        match test() {
            Ok(()) => {
                println!("ktest: {name}: ok");
                passed += 1;
            }
            Err(Fail::Skipped(why)) => {
                println!("ktest: {name}: skipped: {why}");
                skipped += 1;
            }
            Err(Fail::Failed(why)) => {
                println!("ktest: {name}: FAILED: {why}");
                failed += 1;
                failures.push(alloc::format!("{name}: {why}"));
            }
        }
    }
    // The list of failures again, last: on a board the screen scrolls the
    // first ones away before anyone reads them.
    for f in &failures {
        println!("ktest: FAILED: {f}");
    }
    println!("ktest: {passed} passed, {failed} failed, {skipped} skipped");
    failed
}

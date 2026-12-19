//! `plan9.ini`-style boot configuration: `key=value` lines, `#` comments.
//!
//! Keys the kernel reads:
//!
//! - `test=1` runs the in-kernel tests, then boots to `/sys/test/run`
//!   and powers off; `test=trap` takes a deliberate fatal fault;
//!   `test=reset` resets warm once and checks that 9boot recovered the log
//!   ring.
//!
//! Every setting is in the boot process's environment too, as Plan 9 puts
//! `plan9.ini`'s there.
//! - `apic=xapic` (amd64) keeps the local APIC in xAPIC mode even if the
//!   CPU has x2APIC.
//! - `apictimer=oneshot` (amd64) uses the local APIC timer's one-shot count
//!   mode even if the CPU has TSC-deadline mode.
//! - `tsc=hpet` or `tsc=pit` (amd64) calibrates the TSC against that timer
//!   only, even if CPUID reports the frequency or an HPET is present.
//! - `nomsi=1` keeps PCI drivers off MSI and MSI-X, so they use the legacy `INTx`
//!   pin where ACPI routes one (and poll where it does not).
//! - `exit=halt` stops the machine where it would power off (after the
//!   tests, or on a panic), so the report stays on screen. For boards with
//!   no serial console.

use core::sync::atomic::{AtomicBool, Ordering};

/// Set from `exit=halt` by [`Config::apply`].
static HALT_ON_EXIT: AtomicBool = AtomicBool::new(false);
/// Set from `nomsi=1` by [`Config::apply`].
static NO_MSI: AtomicBool = AtomicBool::new(false);
/// Set from `panicreset=1` by [`Config::apply`].
static PANIC_RESET: AtomicBool = AtomicBool::new(false);

/// True if PCI drivers must not use MSI or MSI-X (`nomsi=1`).
pub(crate) fn no_msi() -> bool {
    NO_MSI.load(Ordering::Relaxed)
}

/// True if the kernel should halt rather than power off (`exit=halt`).
pub(crate) fn halt_on_exit() -> bool {
    HALT_ON_EXIT.load(Ordering::Relaxed)
}

/// True if a panic or fatal trap should warm-reset (preserving the log ring)
/// instead of halting (`panicreset=1`).
pub(crate) fn panic_reset() -> bool {
    PANIC_RESET.load(Ordering::Relaxed)
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Config<'a> {
    text: &'a str,
}

/// What a test image asks the kernel to do (`test=`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TestMode {
    /// `test=1`: run the in-kernel tests, then boot with `init` set to
    /// `/sys/test/run` (through `auth/newns`), and power off once it exits
    /// normally.
    Run,
    /// `test=trap`: take a deliberate fatal page fault, so the harness can
    /// check the trap report.
    Trap,
    /// `test=overflow`: overflow a kernel stack, on another CPU if one is
    /// online, so the harness can check the overflow report.
    Overflow,
    /// `test=acpidump`: print every ACPI table in hex and power off, for
    /// `xtask acpidump`.
    AcpiDump,
    /// `test=reset`: on the first boot of a fresh log ring, print a line
    /// and reset warm; on the next, power off. The harness checks that
    /// 9boot reported saving the first boot's log, ending with that line.
    Reset,
    /// `test=cons`: boot as usual, to init and rc on the console, which the
    /// harness types to (`tcons` among it) until it halts the machine
    /// through `/dev/reboot`.
    Cons,
    /// `test=oracle`: boot with `init` set to `/sys/test/oracle`, whose
    /// `toracle` runs the oracle scripts for `xtask oracle`, and power off
    /// once it exits normally.
    Oracle,
}

impl<'a> Config<'a> {
    pub(crate) fn parse(text: &'a str) -> Self {
        Config { text }
    }

    /// The last value given for `key`, if any.
    pub(crate) fn get(&self, key: &str) -> Option<&'a str> {
        self.text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .filter_map(|l| l.split_once('='))
            .filter(|(k, _)| k.trim() == key)
            .map(|(_, v)| v.trim())
            .next_back()
    }

    /// Every setting, in order, as `(key, value)`.
    pub(crate) fn entries(&self) -> impl Iterator<Item = (&'a str, &'a str)> {
        self.text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.trim(), v.trim()))
    }

    /// Records the settings that act outside the code reading the config.
    pub(crate) fn apply(&self) {
        HALT_ON_EXIT.store(self.is("exit", "halt"), Ordering::Relaxed);
        PANIC_RESET.store(self.is("panicreset", "1"), Ordering::Relaxed);
        NO_MSI.store(self.is("nomsi", "1"), Ordering::Relaxed);
    }

    /// True if `key` is set to `value`.
    pub(crate) fn is(&self, key: &str, value: &str) -> bool {
        self.get(key) == Some(value)
    }

    pub(crate) fn test_mode(&self) -> Option<TestMode> {
        match self.get("test")? {
            "1" => Some(TestMode::Run),
            "trap" => Some(TestMode::Trap),
            "overflow" => Some(TestMode::Overflow),
            "acpidump" => Some(TestMode::AcpiDump),
            "reset" => Some(TestMode::Reset),
            "cons" => Some(TestMode::Cons),
            "oracle" => Some(TestMode::Oracle),
            _ => None,
        }
    }
}

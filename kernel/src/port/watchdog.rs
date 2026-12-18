//! Hardware watchdog framework (`#c/watchdog`, `watchdogd`, and panic warm-reset).
//!
//! Hardware watchdog drivers (`amdsbwd`, `sbsa_gwdt`) register a [`Watchdog`]
//! implementation here during boot. User space inspects and controls the
//! watchdog through `#c/watchdog` (`arm <secs>`, `pat`, `disarm`), and
//! `plan9.ini` `watchdog=<secs>` arms the hardware watchdog automatically and
//! starts `watchdogd` to pat it at half the timeout period.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::arch::{self, ExitCode};
use crate::port::clock;
use crate::port::config::{self, Config};
use crate::port::error::{EBADARG, EBADCTL, ENONEXIST, Result};
use crate::port::lock::SpinLock;
use crate::port::proc::{self, Rendez, Spawn};
use crate::println;

/// Hardware watchdog backend registered by a platform driver.
pub(crate) trait Watchdog: Send + Sync {
    /// Short unit name, e.g. `"amdsbwd0"` or `"sbsa_gwdt0"`.
    fn name(&self) -> &str;
    /// Arms the watchdog for `timeout_ms` milliseconds; returns the actual
    /// programmed timeout in milliseconds.
    fn arm(&self, timeout_ms: u64) -> Result<u64>;
    /// Lock-free / `try_lock` variant of [`Self::arm`] for panic context.
    fn try_arm(&self, timeout_ms: u64) -> Option<Result<u64>>;
    /// Reloads/pats the watchdog countdown.
    fn pat(&self);
    /// Disarms/stops the watchdog.
    fn disarm(&self);
    /// Remaining countdown in milliseconds, if the hardware exposes it.
    fn remaining_ms(&self) -> Option<u64> {
        None
    }
}

static ACTIVE: SpinLock<Option<Arc<dyn Watchdog>>> = SpinLock::new(None);
static ARMED: AtomicBool = AtomicBool::new(false);
static TIMEOUT_MS: AtomicU64 = AtomicU64::new(0);
static KPROC_STARTED: AtomicBool = AtomicBool::new(false);

/// Registers the platform hardware watchdog (the first registered wins).
pub(crate) fn register(dog: Arc<dyn Watchdog>) {
    let mut slot = ACTIVE.lock();
    if slot.is_some() {
        return;
    }
    println!("watchdog: registered {}", dog.name());
    *slot = Some(dog);
}

/// True if a hardware watchdog is currently armed.
pub(crate) fn is_armed() -> bool {
    ARMED.load(Ordering::Acquire)
}

/// Disarms any active watchdog (used on clean halt/poweroff).
pub(crate) fn disarm_if_present() {
    let dog = ACTIVE.lock().clone();
    if let Some(dog) = dog {
        dog.disarm();
        ARMED.store(false, Ordering::Release);
        TIMEOUT_MS.store(0, Ordering::Release);
    }
}

/// Status string read from `#c/watchdog`.
pub(crate) fn status() -> String {
    let dog = ACTIVE.lock().clone();
    let Some(dog) = dog else {
        return String::from("none\n");
    };
    let armed = ARMED.load(Ordering::Acquire);
    let timeout = TIMEOUT_MS.load(Ordering::Acquire);
    match (armed, dog.remaining_ms()) {
        (true, Some(rem)) => format!("{} armed timeout={}ms remaining={}ms\n", dog.name(), timeout, rem),
        (true, None) => format!("{} armed timeout={}ms\n", dog.name(), timeout),
        (false, _) => format!("{} disarmed\n", dog.name()),
    }
}

/// Control interface written to `#c/watchdog`: `arm <secs>`, `pat`, `disarm`.
pub(crate) fn ctl(buf: &[u8]) -> Result<()> {
    let text = core::str::from_utf8(buf).map_err(|_| EBADCTL)?;
    let words: alloc::vec::Vec<&str> = text.split_ascii_whitespace().collect();
    let dog = ACTIVE.lock().clone().ok_or(ENONEXIST)?;
    match words.as_slice() {
        ["arm", secs_str] => {
            let secs: u64 = secs_str.parse().map_err(|_| EBADARG)?;
            if secs == 0 {
                return Err(EBADARG.into());
            }
            let ms = secs.saturating_mul(1000);
            let actual = dog.arm(ms)?;
            TIMEOUT_MS.store(actual, Ordering::Release);
            ARMED.store(true, Ordering::Release);
            Ok(())
        }
        ["pat"] => {
            dog.pat();
            Ok(())
        }
        ["disarm"] => {
            dog.disarm();
            ARMED.store(false, Ordering::Release);
            TIMEOUT_MS.store(0, Ordering::Release);
            Ok(())
        }
        _ => Err(EBADCTL.into()),
    }
}

/// Arms the watchdog and starts `watchdogd` if `plan9.ini` specifies
/// `watchdog=<secs>` (with `<secs> > 0`) and a hardware watchdog is present.
pub(crate) fn start_kproc(config: &Config<'_>) {
    let Some(secs_str) = config.get("watchdog") else {
        return;
    };
    let Ok(secs) = secs_str.parse::<u64>() else {
        println!("watchdog: ignoring invalid watchdog={secs_str}");
        return;
    };
    if secs == 0 {
        return;
    }
    let Some(dog) = ACTIVE.lock().clone() else {
        println!("watchdog: watchdog={secs} requested, but no hardware watchdog found");
        return;
    };
    match dog.arm(secs.saturating_mul(1000)) {
        Ok(actual) => {
            TIMEOUT_MS.store(actual, Ordering::Release);
            ARMED.store(true, Ordering::Release);
            println!("watchdog: {} armed ({} ms); starting watchdogd", dog.name(), actual);
        }
        Err(e) => {
            println!("watchdog: {} failed to arm ({secs} s): {e}", dog.name());
            return;
        }
    }
    if KPROC_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let _ = proc::spawn(Spawn::kproc("watchdogd"), watchdogd);
}

fn watchdogd() {
    let Some(s) = proc::sleepable() else {
        return;
    };
    let wait = Rendez::new();
    loop {
        let timeout = TIMEOUT_MS.load(Ordering::Acquire);
        let interval_ms = if timeout > 0 { (timeout / 2).max(1000) } else { 5000 };
        let deadline = clock::now_ns().saturating_add(interval_ms.saturating_mul(1_000_000));
        let _ = wait.tsleep(&s, || false, deadline, false);
        if !ARMED.load(Ordering::Acquire) {
            continue;
        }
        let dog = ACTIVE.lock().clone();
        if let Some(dog) = dog {
            dog.pat();
        }
    }
}

/// Final panic/fatal-trap action after the report and backtrace are printed.
///
/// When `exit=halt` is not set and either `panicreset=1` or an armed hardware
/// watchdog is active, arms a 5 s fallback watchdog and performs a warm reset
/// so `9boot` recovers the panic from the persistent log ring. Otherwise exits
/// normally with failure status (halting on real hardware or exiting QEMU).
pub(crate) fn panic_action() -> ! {
    if !config::halt_on_exit() && (config::panic_reset() || is_armed()) {
        if let Some(slot) = ACTIVE.try_lock()
            && let Some(dog) = slot.as_ref()
        {
            let _ = dog.try_arm(5_000);
        }
        println!("kernel: panic warm reset (preserving log ring)");
        arch::reset(None)
    }
    arch::exit(ExitCode::Failure)
}

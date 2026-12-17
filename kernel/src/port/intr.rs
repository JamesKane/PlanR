//! Interrupt dispatch: a handler per vector (plain `fn()` or context-carrying
//! `fn(usize)`), plus counts for reporting and clean unregister on driver
//! detach.
//!
//! On arm64, `GICv3` LPI vectors (`8192..8192+256`) live in a separate compact
//! table alongside `0..NVEC` so `SLOTS` stays small.

use core::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};

use crate::arch;
use crate::port::lock::SpinLock;

/// A plain interrupt handler. Runs with interrupts off.
pub(crate) type Handler = fn();
/// A context-carrying interrupt handler for multi-instance drivers.
pub(crate) type CtxHandler = fn(usize);

/// First `GICv3` LPI interrupt ID and count supported for MSI/MSI-X on arm64.
pub(crate) const LPI_BASE: usize = 8192;
pub(crate) const LPI_COUNT: usize = 256;

#[derive(Debug)]
struct Slot {
    /// A [`Handler`] or [`CtxHandler`] function pointer, or null.
    handler: AtomicPtr<()>,
    /// Context argument; `usize::MAX` marks a plain `fn()` handler.
    ctx: AtomicUsize,
    count: AtomicU64,
}

#[allow(clippy::declare_interior_mutable_const)] // only an array initializer
const EMPTY: Slot = Slot {
    handler: AtomicPtr::new(core::ptr::null_mut()),
    ctx: AtomicUsize::new(usize::MAX),
    count: AtomicU64::new(0),
};

static SLOTS: [Slot; arch::NVEC] = [EMPTY; arch::NVEC];
static NAMES: SpinLock<[&str; arch::NVEC]> = SpinLock::new([""; arch::NVEC]);

static LPI_SLOTS: [Slot; LPI_COUNT] = [EMPTY; LPI_COUNT];
static LPI_NAMES: SpinLock<[&str; LPI_COUNT]> = SpinLock::new([""; LPI_COUNT]);

/// Why a handler could not be installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Error {
    OutOfRange(usize),
    Busy { vector: usize, owner: &'static str },
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Error::OutOfRange(v) => write!(f, "vector {v} out of range"),
            Error::Busy { vector, owner } => write!(f, "vector {vector} already used by {owner}"),
        }
    }
}

fn slot_for(vector: usize) -> Option<&'static Slot> {
    if vector < arch::NVEC {
        Some(&SLOTS[vector])
    } else if (LPI_BASE..LPI_BASE + LPI_COUNT).contains(&vector) {
        Some(&LPI_SLOTS[vector - LPI_BASE])
    } else {
        None
    }
}

/// Installs plain `handler` for `vector`. The caller enables the source.
pub(crate) fn register(vector: usize, name: &'static str, handler: Handler) -> Result<(), Error> {
    let slot = slot_for(vector).ok_or(Error::OutOfRange(vector))?;
    if vector < arch::NVEC {
        let mut names = NAMES.lock();
        if !slot.handler.load(Ordering::Relaxed).is_null() {
            return Err(Error::Busy {
                vector,
                owner: names[vector],
            });
        }
        names[vector] = name;
        slot.ctx.store(usize::MAX, Ordering::Relaxed);
        slot.handler.store(handler as *mut (), Ordering::Release);
    } else {
        let idx = vector - LPI_BASE;
        let mut names = LPI_NAMES.lock();
        if !slot.handler.load(Ordering::Relaxed).is_null() {
            return Err(Error::Busy {
                vector,
                owner: names[idx],
            });
        }
        names[idx] = name;
        slot.ctx.store(usize::MAX, Ordering::Relaxed);
        slot.handler.store(handler as *mut (), Ordering::Release);
    }
    Ok(())
}

/// Installs context-carrying `handler(ctx)` for `vector` (`ctx` must not be
/// `usize::MAX`).
pub(crate) fn register_ctx(vector: usize, name: &'static str, handler: CtxHandler, ctx: usize) -> Result<(), Error> {
    let slot = slot_for(vector).ok_or(Error::OutOfRange(vector))?;
    if vector < arch::NVEC {
        let mut names = NAMES.lock();
        if !slot.handler.load(Ordering::Relaxed).is_null() {
            return Err(Error::Busy {
                vector,
                owner: names[vector],
            });
        }
        names[vector] = name;
        slot.ctx.store(ctx, Ordering::Relaxed);
        slot.handler.store(handler as *mut (), Ordering::Release);
    } else {
        let idx = vector - LPI_BASE;
        let mut names = LPI_NAMES.lock();
        if !slot.handler.load(Ordering::Relaxed).is_null() {
            return Err(Error::Busy {
                vector,
                owner: names[idx],
            });
        }
        names[idx] = name;
        slot.ctx.store(ctx, Ordering::Relaxed);
        slot.handler.store(handler as *mut (), Ordering::Release);
    }
    Ok(())
}

/// Returns true if `vector` currently has no registered handler.
pub(crate) fn is_free(vector: usize) -> bool {
    slot_for(vector).is_some_and(|s| s.handler.load(Ordering::Acquire).is_null())
}

/// Removes the handler installed on `vector` (used during driver detach).
pub(crate) fn unregister(vector: usize) {
    let Some(slot) = slot_for(vector) else {
        return;
    };
    if vector < arch::NVEC {
        let mut names = NAMES.lock();
        slot.handler.store(core::ptr::null_mut(), Ordering::Release);
        slot.ctx.store(usize::MAX, Ordering::Relaxed);
        names[vector] = "";
    } else {
        let idx = vector - LPI_BASE;
        let mut names = LPI_NAMES.lock();
        slot.handler.store(core::ptr::null_mut(), Ordering::Release);
        slot.ctx.store(usize::MAX, Ordering::Relaxed);
        names[idx] = "";
    }
}

/// Runs the handler for `vector`; false if there is none.
pub(crate) fn dispatch(vector: usize) -> bool {
    let Some(slot) = slot_for(vector) else {
        return false;
    };
    let h = slot.handler.load(Ordering::Acquire);
    if h.is_null() {
        return false;
    }
    slot.count.fetch_add(1, Ordering::Relaxed);
    let ctx = slot.ctx.load(Ordering::Relaxed);
    if ctx == usize::MAX {
        // SAFETY: `register` stores a `Handler` with `ctx == usize::MAX`.
        let h = unsafe { core::mem::transmute::<*mut (), Handler>(h) };
        h();
    } else {
        // SAFETY: `register_ctx` stores a `CtxHandler` with `ctx != usize::MAX`.
        let h = unsafe { core::mem::transmute::<*mut (), CtxHandler>(h) };
        h(ctx);
    }
    true
}

/// How many times `vector`'s handler has run.
pub(crate) fn count(vector: usize) -> u64 {
    slot_for(vector).map_or(0, |s| s.count.load(Ordering::Relaxed))
}

/// Calls `f` with each registered vector, its name and its count.
pub(crate) fn each(mut f: impl FnMut(usize, &str, u64)) {
    {
        let names = NAMES.lock();
        for (v, slot) in SLOTS.iter().enumerate() {
            if !slot.handler.load(Ordering::Relaxed).is_null() {
                f(v, names[v], slot.count.load(Ordering::Relaxed));
            }
        }
    }
    {
        let names = LPI_NAMES.lock();
        for (i, slot) in LPI_SLOTS.iter().enumerate() {
            if !slot.handler.load(Ordering::Relaxed).is_null() {
                f(LPI_BASE + i, names[i], slot.count.load(Ordering::Relaxed));
            }
        }
    }
}

/// Tests run by [`crate::port::ktest`].
pub(crate) mod ktests {
    use core::sync::atomic::{AtomicU64, Ordering};

    use crate::arch;
    use crate::port::clock;
    use crate::port::ktest::TestResult;

    static HITS: AtomicU64 = AtomicU64::new(0);

    fn hit() {
        HITS.fetch_add(1, Ordering::Relaxed);
    }

    /// A software interrupt to this CPU reaches its handler: the whole
    /// controller path, from send through acknowledge and end-of-interrupt.
    pub(crate) fn self_ipi_delivered() -> TestResult {
        static ONCE: AtomicU64 = AtomicU64::new(0);
        if ONCE.fetch_add(1, Ordering::Relaxed) == 0 {
            super::register(arch::TEST_VECTOR, "ktest ipi", hit).map_err(|_| "vector busy")?;
        }
        for round in 1..=3 {
            arch::self_ipi(arch::TEST_VECTOR);
            if !clock::wait_until(|| HITS.load(Ordering::Relaxed) >= round, 1_000_000_000) {
                return Err("not delivered within 1 s".into());
            }
        }
        if super::count(arch::TEST_VECTOR) < 3 {
            return Err("handler count not updated".into());
        }
        Ok(())
    }
}

//! Waiting for a storage device to finish a command, by interrupt where there is one.
//!
//! A driver's command is an [`IoOp`]: `start` posts it, `poll` takes one look at the device. The
//! driver takes its own (spin) lock inside each of those and never holds it across a wait, so
//! nothing sleeps with a lock held. [`IoGate::run`] makes the operations one at a time (the queue
//! and the bounce buffer are single), spins briefly, then sleeps in short slices.
//!
//! Completion never depends on the interrupt: after every slice, whether it ended on the
//! interrupt or on the clock, the waiter polls the device itself. The interrupt only ends a
//! slice early, so a lost or misrouted one costs a couple of milliseconds, not a hang. A caller
//! that cannot sleep (interrupts off, no thread) spins instead.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::port::clock;
use alloc::sync::Arc;

use crate::port::error::Result;
use crate::port::irq::IntxMember;
use crate::port::lock::SpinLock;
use crate::port::proc::{self, Rendez};

/// One command on a device.
pub(crate) trait IoOp {
    /// Posts the command to the device.
    fn start(&mut self) -> Result<()>;
    /// One look at the device: `None` while the command is still running.
    fn poll(&mut self) -> Option<Result<()>>;
    /// The wait gave up. The command may still complete, and the driver must cope.
    fn timed_out(&mut self);
}

/// Polls with no sleep before the first slice, so a fast device is not slowed by the scheduler.
const SPIN_POLLS: u32 = 4000;
/// The longest a waiter sleeps without looking, interrupt or no interrupt.
const SLICE_NS: u64 = 2_000_000;
/// How long to wait for the device (and for its previous command) before giving up.
pub(crate) const TIMEOUT_NS: u64 = 2_000_000_000;

pub(crate) struct IoGate {
    /// A command owns the queue and the buffer.
    busy: AtomicBool,
    idle: Rendez,
    /// The interrupt has fired since the waiter last looked.
    pending: AtomicBool,
    wait: Rendez,
    /// An interrupt is wired to `irq`; without one the waiter spins.
    armed: AtomicBool,
    /// On a legacy `INTx` line, the function's membership, re-armed before each sleep: its
    /// handler masks the function, and only the waiter knows when the device is acknowledged.
    intx: SpinLock<Option<Arc<IntxMember>>>,
}

impl IoGate {
    const fn new() -> Self {
        Self {
            busy: AtomicBool::new(false),
            idle: Rendez::new(),
            pending: AtomicBool::new(false),
            wait: Rendez::new(),
            armed: AtomicBool::new(false),
            intx: SpinLock::new(None),
        }
    }

    /// Records that the device's interrupt reaches [`IoGate::irq`], so waiters may sleep.
    pub(crate) fn arm(&self) {
        self.armed.store(true, Ordering::Release);
    }

    /// Records the legacy-line membership to re-arm; see the field.
    pub(crate) fn set_intx(&self, m: Arc<IntxMember>) {
        *self.intx.lock() = Some(m);
    }

    /// Called from the interrupt handler: lock-free.
    pub(crate) fn irq(&self) {
        IRQS.fetch_add(1, Ordering::Relaxed);
        self.pending.store(true, Ordering::Release);
        self.wait.wakeup_all();
    }

    /// Runs `op` to completion, or `Err` on a timeout.
    pub(crate) fn run(&self, op: &mut dyn IoOp, timeout_ns: u64) -> Result<()> {
        let s = proc::sleepable();
        let deadline = clock::now_ns().saturating_add(timeout_ns);
        while self
            .busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            let now = clock::now_ns();
            if now >= deadline {
                return Err("storage device busy".into());
            }
            if let Some(s) = &s {
                let until = deadline.min(now.saturating_add(10_000_000));
                let _ = self.idle.tsleep(s, || !self.busy.load(Ordering::Acquire), until, false);
            } else {
                core::hint::spin_loop();
            }
        }
        let r = self.execute(op, s.is_some() && self.armed.load(Ordering::Acquire), deadline);
        self.busy.store(false, Ordering::Release);
        self.idle.wakeup_all();
        r
    }

    /// Lets a masked legacy-line function interrupt again (the previous command has been
    /// acknowledged, or this one is about to be posted).
    fn rearm(&self) {
        if let Some(m) = self.intx.lock().as_ref() {
            m.rearm();
        }
    }

    fn execute(&self, op: &mut dyn IoOp, may_sleep: bool, deadline: u64) -> Result<()> {
        self.rearm();
        op.start()?;
        let mut spins = 0u32;
        loop {
            // Cleared before the look, so an interrupt between the look and the sleep
            // is still seen by the sleep's condition.
            self.pending.store(false, Ordering::Release);
            if let Some(r) = op.poll() {
                return r;
            }
            let now = clock::now_ns();
            if now >= deadline {
                op.timed_out();
                return Err("storage command timed out".into());
            }
            if may_sleep && spins >= SPIN_POLLS {
                if let Some(s) = proc::sleepable() {
                    self.rearm();
                    let until = deadline.min(now.saturating_add(SLICE_NS));
                    let _ = self
                        .wait
                        .tsleep(&s, || self.pending.load(Ordering::Acquire), until, false);
                }
            } else {
                spins = spins.saturating_add(1);
                core::hint::spin_loop();
            }
        }
    }
}

/// Storage interrupts taken since boot, for the tests that check the vectors really fire.
static IRQS: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn irq_count() -> usize {
    IRQS.load(Ordering::Relaxed)
}

const MAX_GATES: usize = 32;
static GATES: [IoGate; MAX_GATES] = [const { IoGate::new() }; MAX_GATES];
static NEXT_GATE: AtomicUsize = AtomicUsize::new(0);

/// A gate for a new device, and the slot number its interrupt handler passes to [`irq`]. Gates
/// are not given back; when they run out the caller falls back to a private, spinning gate.
pub(crate) fn alloc_gate() -> Option<(usize, &'static IoGate)> {
    let i = NEXT_GATE.fetch_add(1, Ordering::AcqRel);
    GATES.get(i).map(|g| (i, g))
}

/// An interrupt handler body: wakes the waiter on gate `slot`.
pub(crate) fn irq(slot: usize) {
    if let Some(g) = GATES.get(slot) {
        g.irq();
    }
}

/// A gate that no interrupt feeds, for a device with no vector or when the slots are used up;
/// its waiters spin. Leaked: it lives as long as the kernel.
pub(crate) fn private_gate() -> &'static IoGate {
    alloc::boxed::Box::leak(alloc::boxed::Box::new(IoGate::new()))
}
